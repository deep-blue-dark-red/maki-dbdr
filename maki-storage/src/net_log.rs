//! Structured `INFO` logging for outbound network calls.
//!
//! Every outbound HTTP, TCP, and remote call goes through these helpers so the
//! URL and call name are recorded at least once with structured `tracing`
//! fields (`call`, `method`, `url` / `addr`).

/// Logs an outbound HTTP request with its call label, HTTP method, and URL.
/// The query is dropped: providers such as Google carry the API key there.
pub fn log_http(call: &str, method: &str, url: &str) {
    let url = url.split_once('?').map_or(url, |(base, _)| base);
    tracing::info!(call, method, url, "outbound HTTP request");
}

/// Logs an outbound `isahc::Request` with its call label, HTTP method, and URL.
pub fn log_http_request<T>(call: &str, request: &isahc::Request<T>) {
    let url = request.uri().to_string();
    log_http(call, request.method().as_str(), &url);
}

/// Logs an outbound TCP connection with its call label and destination address.
pub fn log_tcp(call: &str, addr: &str) {
    tracing::info!(call, addr, "outbound TCP connection");
}

/// Logs an outbound non-HTTP remote call (such as `git clone` or `git fetch`).
pub fn log_remote(call: &str, url: &str) {
    tracing::info!(call, url, "outbound remote call");
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tracing::field::{Field, Visit};
    use tracing::{Event, Subscriber};
    use tracing_subscriber::layer::{Context, Layer};
    use tracing_subscriber::prelude::*;

    use super::*;

    #[derive(Default)]
    struct FieldCapture(Vec<(String, String)>);

    impl Visit for FieldCapture {
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.push((field.name().to_owned(), value.to_owned()));
        }

        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.push((field.name().to_owned(), format!("{value:?}")));
        }
    }

    type RecordedEvent = Vec<(String, String)>;

    struct CaptureLayer(Arc<Mutex<Vec<RecordedEvent>>>);

    impl<S: Subscriber> Layer<S> for CaptureLayer {
        fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
            let mut visitor = FieldCapture::default();
            event.record(&mut visitor);
            self.0.lock().unwrap().push(visitor.0);
        }
    }

    const SECRET: &str = "k123";
    const URL_WITHOUT_QUERY: &str = "https://example.com/v1/models";

    /// Google puts its API key in `?key=`, so the query must never reach the log.
    #[test]
    fn log_http_request_emits_structured_call_method_and_url_without_query() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(CaptureLayer(Arc::clone(&events)));
        let req = isahc::Request::builder()
            .method("GET")
            .uri(format!("{URL_WITHOUT_QUERY}?key={SECRET}&pageSize=100"))
            .body(())
            .unwrap();

        tracing::subscriber::with_default(subscriber, || {
            log_http_request("test_list_models", &req);
        });

        let captured = events.lock().unwrap();
        assert_eq!(captured.len(), 1);
        let fields = &captured[0];
        assert!(fields.contains(&("call".into(), "test_list_models".into())));
        assert!(fields.contains(&("method".into(), "GET".into())));
        assert!(fields.contains(&("url".into(), URL_WITHOUT_QUERY.into())));
        assert!(fields.iter().all(|(_, value)| !value.contains(SECRET)));
    }

    #[test]
    fn log_tcp_and_remote_emit_structured_fields() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(CaptureLayer(Arc::clone(&events)));

        tracing::subscriber::with_default(subscriber, || {
            log_tcp("test_tcp", "127.0.0.1:8080");
            log_remote("git_clone", "https://github.com/org/repo.git");
        });

        let captured = events.lock().unwrap();
        assert_eq!(captured.len(), 2);
        assert!(captured[0].contains(&("call".into(), "test_tcp".into())));
        assert!(captured[0].contains(&("addr".into(), "127.0.0.1:8080".into())));
        assert!(captured[1].contains(&("call".into(), "git_clone".into())));
        assert!(captured[1].contains(&("url".into(), "https://github.com/org/repo.git".into())));
    }
}
