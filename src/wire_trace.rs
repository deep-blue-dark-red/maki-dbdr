//! Routes curl's debug events for provider requests into the wire log.
//!
//! isahc turns curl's verbose output into `tracing` events inside a span it
//! opens per transfer. A provider request is sent inside a [`WIRE_TARGET`]
//! span, itself inside the session's span, so an event's scope says both that
//! it belongs in a wire log and in whose.

use std::fmt::{self, Write};

use log::{Level as LogLevel, LevelFilter as LogLevelFilter, Log, Metadata, Record};
use maki_providers::WIRE_TARGET;
use maki_providers::wire_log::CURL_BYTES_TARGET;
use maki_storage::session_span::{SESSION_TARGET, session_in_scope};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

const CURL_TARGET_PREFIX: &str = "isahc";
const CURL_TRANSFER_TARGET: &str = "isahc::handler";
const MESSAGE_FIELD: &str = "message";

static CURL_VERBOSE_SWITCH: CurlVerboseSwitch = CurlVerboseSwitch;

/// Receives `(session id, transfer, event target, event message)`.
pub type WireSink = fn(&str, u64, &str, &str);

pub struct WireLayer(pub WireSink);

/// What [`WireLayer`] must see: the spans that place an event, curl's
/// informational lines, and the bytes it sent and received.
pub fn wire_targets() -> Targets {
    Targets::new()
        .with_target(SESSION_TARGET, Level::ERROR)
        .with_target(WIRE_TARGET, Level::ERROR)
        .with_target(CURL_TRANSFER_TARGET, Level::DEBUG)
        .with_target(CURL_BYTES_TARGET, Level::TRACE)
}

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for WireLayer {
    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let target = event.metadata().target();
        if !target.starts_with(CURL_TARGET_PREFIX) {
            return;
        }
        let transfer = ctx
            .event_scope(event)
            .and_then(|mut scope| scope.find(|span| span.metadata().target() == WIRE_TARGET));
        let session = ctx.event_scope(event).and_then(session_in_scope);
        let (Some(transfer), Some(session)) = (transfer, session) else {
            return;
        };
        let mut message = MessageVisitor(String::new());
        event.record(&mut message);
        (self.0)(&session, transfer.id().into_u64(), target, &message.0);
    }
}

struct MessageVisitor(String);

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == MESSAGE_FIELD {
            let _ = write!(self.0, "{value:?}");
        }
    }
}

/// isahc asks curl for debug output only when the `log` crate says its
/// transfer module logs at debug, whatever `tracing` is listening for. This
/// logger answers yes exactly while wire logging is on and records nothing:
/// the events themselves arrive through `tracing`.
struct CurlVerboseSwitch;

impl Log for CurlVerboseSwitch {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target().starts_with(CURL_TARGET_PREFIX)
            && metadata.level() <= LogLevel::Debug
            && maki_config::LOG_API.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn log(&self, _: &Record<'_>) {}

    fn flush(&self) {}
}

pub fn install_curl_verbose_switch() {
    if log::set_logger(&CURL_VERBOSE_SWITCH).is_ok() {
        log::set_max_level(LogLevelFilter::Debug);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use maki_storage::session_span::{SessionLayer, session_span};
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    const SESSION: &str = "wire-session";
    const CONNECTED: &str = "Connected to api";
    const SENT: &str = ">> POST / HTTP/1.1";

    static SEEN: Mutex<Vec<(String, String, String)>> = Mutex::new(Vec::new());

    fn collect(session: &str, _: u64, target: &str, message: &str) {
        SEEN.lock()
            .unwrap()
            .push((session.into(), target.into(), message.into()));
    }

    fn curl_events() {
        let _transfer = tracing::debug_span!(target: CURL_TRANSFER_TARGET, "handler").entered();
        tracing::debug!(target: CURL_TRANSFER_TARGET, "{CONNECTED}");
        tracing::trace!(target: CURL_BYTES_TARGET, "{SENT}");
    }

    #[test]
    fn only_provider_requests_of_a_session_are_routed() {
        let subscriber = tracing_subscriber::registry()
            .with(SessionLayer)
            .with(WireLayer(collect).with_filter(wire_targets()));
        tracing::subscriber::with_default(subscriber, || {
            curl_events();
            let _session = session_span(SESSION).entered();
            curl_events();
            let _wire = tracing::error_span!(target: WIRE_TARGET, "wire").entered();
            curl_events();
        });

        let expected = [(CURL_TRANSFER_TARGET, CONNECTED), (CURL_BYTES_TARGET, SENT)]
            .map(|(target, message)| (SESSION.to_owned(), target.to_owned(), message.to_owned()));
        assert_eq!(*SEEN.lock().unwrap(), expected);
    }
}
