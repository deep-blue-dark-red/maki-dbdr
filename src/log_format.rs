use std::cell::RefCell;
use std::fmt::{self, Write};
use std::sync::Arc;

use jiff::Timestamp;
use jiff::tz::TimeZone;
use maki_storage::session_span::{SESSION_TARGET, session_in_scope};
use tracing::{Event, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields, FormattedFields};
use tracing_subscriber::registry::LookupSpan;

const TIMESTAMP_FORMAT: &str = "%Y-%m-%d %H:%M:%S%.3f";
const TIMESTAMP_WIDTH: usize = "2026-01-01 00:00:00.000".len();
const LEVEL_WIDTH: usize = "ERROR".len();
const TARGET_WIDTH: usize = 28;
const COLUMN_GAP: &str = " ";
const MESSAGE_COLUMN: usize = TIMESTAMP_WIDTH + LEVEL_WIDTH + TARGET_WIDTH + 3 * COLUMN_GAP.len();
const TRUNCATION_MARK: char = '~';
const SPAN_PREFIX: &str = "  in ";
const SPAN_SEPARATOR: &str = ":";

thread_local! {
    static EVENT_SESSION: RefCell<Option<Arc<str>>> = const { RefCell::new(None) };
}

/// The session of the event just formatted on this thread. The fmt layer
/// writes each event right after formatting it, on the same thread, so this
/// is how its writer learns which file the line belongs in without asking the
/// dispatcher it is already inside.
pub fn take_event_session() -> Option<Arc<str>> {
    EVENT_SESSION.take()
}

/// One event per line, in fixed-width columns:
///
/// ```text
/// 2026-11-19 20:31:07.412 INFO  maki_agent::mcp              starting MCP cwd=/src
/// ```
///
/// Long targets keep their tail, the part that names the module. A message
/// that spans lines continues under the message column, so the first three
/// columns always read as a table. The session span is left out: the file
/// already names it.
pub struct TabularFormat {
    tz: TimeZone,
}

impl TabularFormat {
    pub fn new() -> Self {
        Self {
            tz: TimeZone::system(),
        }
    }
}

impl<S, N> FormatEvent<S, N> for TabularFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let meta = event.metadata();
        let now = Timestamp::now().to_zoned(self.tz.clone());
        write!(
            writer,
            "{}{COLUMN_GAP}{:<LEVEL_WIDTH$}{COLUMN_GAP}",
            now.strftime(TIMESTAMP_FORMAT),
            meta.level().as_str(),
        )?;
        write_target(&mut writer, meta.target())?;
        writer.write_str(COLUMN_GAP)?;

        let mut body = Continuation(&mut writer);
        ctx.field_format()
            .format_fields(Writer::new(&mut body), event)?;
        EVENT_SESSION.set(ctx.event_scope().and_then(session_in_scope));
        if let Some(scope) = ctx.event_scope() {
            let mut separator = SPAN_PREFIX;
            for span in scope
                .from_root()
                .filter(|span| span.metadata().target() != SESSION_TARGET)
            {
                write!(body, "{separator}{}", span.name())?;
                separator = SPAN_SEPARATOR;
                if let Some(fields) = span.extensions().get::<FormattedFields<N>>()
                    && !fields.is_empty()
                {
                    write!(body, "{{{fields}}}")?;
                }
            }
        }
        writeln!(writer)
    }
}

fn write_target(writer: &mut impl Write, target: &str) -> fmt::Result {
    if target.len() <= TARGET_WIDTH {
        return write!(writer, "{target:<TARGET_WIDTH$}");
    }
    let mut start = target.len() + TRUNCATION_MARK.len_utf8() - TARGET_WIDTH;
    while !target.is_char_boundary(start) {
        start += 1;
    }
    write!(writer, "{TRUNCATION_MARK}{}", &target[start..])
}

/// Indents every line after the first to the message column.
struct Continuation<'a, W>(&'a mut W);

impl<W: Write> Write for Continuation<'_, W> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let mut lines = s.split('\n');
        if let Some(first) = lines.next() {
            self.0.write_str(first)?;
        }
        for line in lines {
            write!(self.0, "\n{:MESSAGE_COLUMN$}{line}", "")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Mutex;

    use maki_storage::session_span::{SessionLayer, session_span};
    use test_case::test_case;
    use tracing_subscriber::fmt::MakeWriter;
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    const SESSION_A: &str = "session-a";
    const SESSION_B: &str = "session-b";
    const MESSAGE: &str = "routed";

    type CapturedLine = (Option<Arc<str>>, String);

    /// Records which session each written line was handed with.
    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<CapturedLine>>>);

    impl io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let line = String::from_utf8_lossy(buf).into_owned();
            self.0.lock().unwrap().push((take_event_session(), line));
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl MakeWriter<'_> for Capture {
        type Writer = Self;

        fn make_writer(&self) -> Self {
            self.clone()
        }
    }

    const SHORT_TARGET: &str = "maki::cmd";
    const LONG_TARGET: &str = "maki_agent::mcp::oauth::callback::server";
    const LONG_TARGET_TAIL: &str = "~cp::oauth::callback::server";

    #[test_case(SHORT_TARGET, &format!("{SHORT_TARGET:<TARGET_WIDTH$}") ; "short_target_is_padded")]
    #[test_case(LONG_TARGET, LONG_TARGET_TAIL ; "long_target_keeps_its_tail")]
    fn target_fills_its_column(target: &str, expected: &str) {
        let mut out = String::new();
        write_target(&mut out, target).unwrap();
        assert_eq!(out, expected);
        assert_eq!(out.chars().count(), TARGET_WIDTH);
    }

    #[test]
    fn continuation_lines_start_at_the_message_column() {
        let mut out = String::new();
        Continuation(&mut out).write_str("first\nsecond").unwrap();
        assert_eq!(out, format!("first\n{:MESSAGE_COLUMN$}second", ""));
    }

    #[test]
    fn each_line_reaches_the_writer_with_its_own_session() {
        let capture = Capture::default();
        let subscriber = tracing_subscriber::registry().with(SessionLayer).with(
            tracing_subscriber::fmt::layer()
                .event_format(TabularFormat::new())
                .with_writer(capture.clone()),
        );
        tracing::subscriber::with_default(subscriber, || {
            tracing::error!("{MESSAGE}");
            let a = session_span(SESSION_A);
            let b = session_span(SESSION_B);
            a.in_scope(|| tracing::error!("{MESSAGE}"));
            b.in_scope(|| tracing::error!("{MESSAGE}"));
        });

        let lines = capture.0.lock().unwrap();
        let sessions: Vec<_> = lines.iter().map(|(s, _)| s.as_deref()).collect();
        assert_eq!(sessions, [None, Some(SESSION_A), Some(SESSION_B)]);
        for (_, line) in lines.iter() {
            assert!(line.ends_with(&format!(" {MESSAGE}\n")), "{line:?}");
        }
    }
}
