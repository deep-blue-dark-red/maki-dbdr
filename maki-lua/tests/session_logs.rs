//! Plugins run on the shared Lua thread, so their logs must carry the session
//! of the call that ran them, not of whatever the thread last did. Its own
//! binary because it owns the process-wide subscriber.

use std::sync::{Arc, Mutex};

use maki_agent::AgentMode;
use maki_agent::tools::ToolRegistry;
use maki_agent::tools::test_support::stub_ctx;
use maki_lua::PluginHost;
use maki_storage::session_span::{SessionLayer, session_in_scope, session_span};
use serde_json::json;
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;

const PLUGIN_LOG_TARGET: &str = "maki_lua::api::log";
const TOOL: &str = "log_once";
const SESSION_A: &str = "session-a";
const SESSION_B: &str = "session-b";
const LOGGING_PLUGIN: &str = r#"
maki.api.register_tool({
    name = "log_once",
    description = "logs one line",
    schema = { type = "object", properties = {}, additionalProperties = false },
    handler = function(_, ctx)
        maki.log.warn("from the plugin")
        return "ok"
    end,
})
"#;

type Seen = Arc<Mutex<Vec<Option<Arc<str>>>>>;

struct PluginLogSessions(Seen);

impl<S: Subscriber + for<'a> LookupSpan<'a>> Layer<S> for PluginLogSessions {
    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        if event.metadata().target() == PLUGIN_LOG_TARGET {
            let session = ctx.event_scope(event).and_then(session_in_scope);
            self.0.lock().unwrap().push(session);
        }
    }
}

#[test]
fn plugin_logs_carry_the_calling_session() {
    let seen = Seen::default();
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry()
            .with(SessionLayer)
            .with(PluginLogSessions(Arc::clone(&seen))),
    )
    .unwrap();

    let registry = Arc::new(ToolRegistry::new());
    let host = PluginHost::new(Arc::clone(&registry)).unwrap();
    host.load_source("logging_plugin", LOGGING_PLUGIN).unwrap();
    let entry = registry.get(TOOL).unwrap();
    let ctx = stub_ctx(&AgentMode::Build);
    for session in [SESSION_A, SESSION_B] {
        let invocation = entry.tool.parse(&json!({})).unwrap();
        let _span = session_span(session).entered();
        smol::block_on(invocation.execute(&ctx)).output.unwrap();
    }

    let seen = seen.lock().unwrap();
    let sessions: Vec<_> = seen.iter().map(|s| s.as_deref()).collect();
    assert_eq!(sessions, [Some(SESSION_A), Some(SESSION_B)]);
}
