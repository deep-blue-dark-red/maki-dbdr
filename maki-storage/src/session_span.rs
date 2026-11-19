//! Which session a piece of work belongs to, carried by a `session` span
//! instead of a process global: a process runs many sessions at once (tabs,
//! subagents, ACP clients), so "the current session" only means something
//! relative to the code that is running.
//!
//! Wrap each session's work in [`session_span`]; logs and wire logs emitted
//! inside it find the id with [`session_in_scope`] or [`current_session`].

use std::fmt;
use std::sync::Arc;

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id};
use tracing::{Span, Subscriber};
use tracing_subscriber::Registry;
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::{LookupSpan, Scope};

/// Its own target so a log filter can always enable it: a disabled span
/// carries no session, and every line inside it would lose its file.
pub const SESSION_TARGET: &str = "maki::session";
pub const SESSION_SPAN: &str = "session";
const SESSION_FIELD: &str = "id";

struct SessionTag(Arc<str>);

pub fn session_span(id: &str) -> Span {
    tracing::error_span!(target: SESSION_TARGET, SESSION_SPAN, id)
}

/// Records each session span's id where [`session_in_scope`] can find it.
pub struct SessionLayer;

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for SessionLayer {
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        if attrs.metadata().target() != SESSION_TARGET {
            return;
        }
        let mut visitor = IdVisitor(None);
        attrs.record(&mut visitor);
        if let (Some(session), Some(span)) = (visitor.0, ctx.span(id)) {
            span.extensions_mut().insert(SessionTag(session));
        }
    }
}

struct IdVisitor(Option<Arc<str>>);

impl Visit for IdVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == SESSION_FIELD {
            self.0 = Some(value.into());
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == SESSION_FIELD {
            self.0 = Some(format!("{value:?}").into());
        }
    }
}

/// The innermost session among `scope`'s spans.
pub fn session_in_scope<'a, R: LookupSpan<'a>>(scope: Scope<'a, R>) -> Option<Arc<str>> {
    scope.into_iter().find_map(|span| {
        span.extensions()
            .get::<SessionTag>()
            .map(|tag| Arc::clone(&tag.0))
    })
}

/// The session the calling code runs in. Not for use while a subscriber is
/// dispatching an event; formatters read the event's own scope instead.
pub fn current_session() -> Option<Arc<str>> {
    Span::current()
        .with_subscriber(|(id, dispatch)| {
            let registry = dispatch.downcast_ref::<Registry>()?;
            session_in_scope(registry.span(id)?.scope())
        })
        .flatten()
}

#[cfg(test)]
mod tests {
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    const OUTER: &str = "outer-session";
    const INNER: &str = "inner-session";

    fn with_sessions(f: impl FnOnce()) {
        let subscriber = Registry::default().with(SessionLayer);
        tracing::subscriber::with_default(subscriber, f);
    }

    #[test]
    fn no_span_means_no_session() {
        with_sessions(|| assert_eq!(current_session(), None));
    }

    #[test]
    fn innermost_session_wins() {
        with_sessions(|| {
            let _outer = session_span(OUTER).entered();
            assert_eq!(current_session().as_deref(), Some(OUTER));
            let _inner = session_span(INNER).entered();
            assert_eq!(current_session().as_deref(), Some(INNER));
        });
    }

    #[test]
    fn session_survives_nested_spans() {
        with_sessions(|| {
            let _session = session_span(OUTER).entered();
            let _work = tracing::error_span!("work").entered();
            assert_eq!(current_session().as_deref(), Some(OUTER));
        });
    }
}
