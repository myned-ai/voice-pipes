use std::sync::atomic::{AtomicUsize, Ordering};

use super::proto::text_processor_service_server::TextProcessorService;
use super::*;
use crate::api::param_schema::ParamDescriptor;
use crate::text::TextProcessorError;

/// What the fake does when asked to stream.
#[derive(Clone, Copy)]
enum Stream {
    /// Two fragments and an end marker.
    Completes,
    /// One fragment, then a failure whose message names a secret.
    FailsAfterOne,
    /// One fragment, then a panic.
    PanicsAfterOne,
    /// One fragment, then waits for cancellation and counts it.
    WaitsForCancel,
}

struct Fake {
    name: &'static str,
    stream: Stream,
    cancelled: Arc<AtomicUsize>,
}

impl Fake {
    fn named(name: &'static str) -> Arc<dyn TextProcessor> {
        Self::streaming(name, Stream::Completes, Arc::default())
    }

    fn streaming(
        name: &'static str,
        stream: Stream,
        cancelled: Arc<AtomicUsize>,
    ) -> Arc<dyn TextProcessor> {
        Arc::new(Self {
            name,
            stream,
            cancelled,
        })
    }
}

const SECRET: &str = "upstream said: key sk-live-123 was rejected";

#[async_trait::async_trait]
impl TextProcessor for Fake {
    fn name(&self) -> &str {
        self.name
    }

    async fn process(&self, input: &str) -> Result<String, TextProcessorError> {
        if input == "fail" {
            return Err(TextProcessorError::new(self.name, SECRET));
        }
        Ok(format!("{}:{input}", self.name))
    }

    async fn process_stream(
        &self,
        input: &str,
        tx: mpsc::Sender<TextFragment>,
        cancel: CancellationToken,
    ) -> Result<(), TextProcessorError> {
        let _ = tx.send(TextFragment::new(input.to_string())).await;
        match self.stream {
            Stream::Completes => {
                let _ = tx.send(TextFragment::new(" more")).await;
                let _ = tx
                    .send(
                        TextFragment::new("")
                            .with_is_end_of_response(true)
                            .with_token_count(Some(2)),
                    )
                    .await;
                Ok(())
            }
            Stream::FailsAfterOne => Err(TextProcessorError::new(self.name, SECRET)),
            Stream::PanicsAfterOne => panic!("the processor panicked"),
            Stream::WaitsForCancel => {
                cancel.cancelled().await;
                self.cancelled.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }
    }
}

fn service(processor: Arc<dyn TextProcessor>) -> TextProcessorServiceImpl {
    TextProcessorServiceImpl::new(processor, Vec::new(), serde_json::Map::new())
}

/// A service whose builder hands out `session-<n>` processors and counts
/// how many it built.
fn per_session_service() -> (TextProcessorServiceImpl, Arc<AtomicUsize>) {
    let built = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&built);
    let builder: SessionProcessorBuilder = Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
        Ok(Fake::named("per-session"))
    });
    (
        service(Fake::named("shared")).with_session_builder(builder),
        built,
    )
}

fn with_session(id: &str) -> tonic::metadata::MetadataMap {
    let mut metadata = tonic::metadata::MetadataMap::new();
    metadata.insert(
        crate::grpc::client::SESSION_ID_HEADER,
        id.parse().expect("a header value"),
    );
    metadata
}

fn request(text: &str) -> Request<proto::ProcessRequest> {
    Request::new(proto::ProcessRequest {
        text: text.to_string(),
    })
}

// ── Session table ───────────────────────────────────────────

/// The table is keyed by a header the caller chooses, so it is bounded:
/// past the cap the oldest session goes, and the count never passes it.
#[test]
fn the_session_table_drops_the_oldest_past_its_cap() {
    let mut table = SessionTable::default();
    for n in 0..MAX_SESSIONS + 10 {
        table.insert(format!("s{n}"), Fake::named("p"));
    }
    assert_eq!(table.entries.len(), MAX_SESSIONS);
    assert_eq!(table.order.len(), MAX_SESSIONS);
    assert!(table.get("s0").is_none());
    assert!(table.get("s9").is_none());
    assert!(table.get("s10").is_some());
    assert!(table.get(&format!("s{}", MAX_SESSIONS + 9)).is_some());
}

/// Writing an id again replaces its processor without a second place in
/// the eviction order, so a caller repeating one id cannot push others out.
#[test]
fn rewriting_a_session_takes_no_second_slot() {
    let mut table = SessionTable::default();
    table.insert("a".to_string(), Fake::named("first"));
    table.insert("b".to_string(), Fake::named("other"));
    for _ in 0..MAX_SESSIONS * 2 {
        table.insert("a".to_string(), Fake::named("again"));
    }
    assert_eq!(table.order.len(), 2);
    assert_eq!(table.get("a").expect("a").name(), "again");
    assert!(table.get("b").is_some());
}

// ── Which processor serves a call ───────────────────────────

#[test]
fn without_a_builder_every_call_shares_one_processor() {
    let svc = service(Fake::named("shared"));
    let got = svc
        .resolve_processor(&with_session("abc"))
        .expect("resolved");
    assert_eq!(got.name(), "shared");
    assert!(svc.sessions.lock().entries.is_empty());
}

#[test]
fn a_call_without_a_usable_session_id_shares_the_processor() {
    let (svc, built) = per_session_service();
    let none = tonic::metadata::MetadataMap::new();
    assert_eq!(
        svc.resolve_processor(&none).expect("resolved").name(),
        "shared"
    );
    for blank in ["", "   "] {
        let got = svc
            .resolve_processor(&with_session(blank))
            .expect("resolved");
        assert_eq!(got.name(), "shared", "{blank:?}");
    }
    assert_eq!(built.load(Ordering::SeqCst), 0);
    assert!(svc.sessions.lock().entries.is_empty());
}

#[test]
fn one_session_id_gets_one_processor_for_all_its_calls() {
    let (svc, built) = per_session_service();
    let first = svc
        .resolve_processor(&with_session("abc"))
        .expect("resolved");
    let again = svc
        .resolve_processor(&with_session("abc"))
        .expect("resolved");
    let padded = svc
        .resolve_processor(&with_session(" abc "))
        .expect("resolved");
    let other = svc
        .resolve_processor(&with_session("xyz"))
        .expect("resolved");

    assert_eq!(first.name(), "per-session");
    assert!(Arc::ptr_eq(&first, &again));
    assert!(
        Arc::ptr_eq(&first, &padded),
        "padding names the same session"
    );
    assert!(!Arc::ptr_eq(&first, &other));
    assert_eq!(built.load(Ordering::SeqCst), 2);
}

/// A caller minting a new id per call cannot grow the table past its cap.
#[test]
fn many_session_ids_do_not_grow_the_table_without_bound() {
    let (svc, built) = per_session_service();
    for n in 0..MAX_SESSIONS + 50 {
        svc.resolve_processor(&with_session(&format!("minted-{n}")))
            .expect("resolved");
    }
    assert_eq!(built.load(Ordering::SeqCst), MAX_SESSIONS + 50);
    assert_eq!(svc.sessions.lock().entries.len(), MAX_SESSIONS);
}

#[test]
fn a_builder_that_fails_is_an_internal_error_and_stores_nothing() {
    let builder: SessionProcessorBuilder = Arc::new(|| Err("model not loaded".to_string()));
    let svc = service(Fake::named("shared")).with_session_builder(builder);
    let Err(status) = svc.resolve_processor(&with_session("abc")) else {
        panic!("a failed build resolved to a processor");
    };
    assert_eq!(status.code(), tonic::Code::Internal);
    assert!(svc.sessions.lock().entries.is_empty());
}

// ── Process ─────────────────────────────────────────────────

#[tokio::test]
async fn process_returns_the_processors_text() {
    let svc = service(Fake::named("shared"));
    let reply = svc.process(request("hi")).await.expect("processed");
    assert_eq!(reply.into_inner().text, "shared:hi");
}

/// A failure tells the caller that it failed and nothing about why: the
/// processor's own message can quote an upstream response.
#[tokio::test]
async fn a_failure_does_not_carry_the_processors_message() {
    let svc = service(Fake::named("shared"));
    let status = svc.process(request("fail")).await.expect_err("failed");
    assert_eq!(status.code(), tonic::Code::Internal);
    assert!(
        !status.message().contains("sk-live"),
        "{}",
        status.message()
    );
}

// ── ProcessStream ───────────────────────────────────────────

async fn collect(
    svc: &TextProcessorServiceImpl,
    text: &str,
) -> Vec<Result<proto::TextFragment, Status>> {
    let stream = svc
        .process_stream(request(text))
        .await
        .expect("a stream")
        .into_inner();
    stream.collect().await
}

#[tokio::test]
async fn a_stream_carries_every_fragment_and_ends_cleanly() {
    let svc = service(Fake::named("shared"));
    let items = collect(&svc, "hello").await;
    let fragments: Vec<_> = items
        .into_iter()
        .map(|item| item.expect("no error on a clean stream"))
        .collect();
    let texts: Vec<_> = fragments.iter().map(|f| f.text.as_str()).collect();
    assert_eq!(texts, ["hello", " more", ""]);
    let last = fragments.last().expect("an end marker");
    assert!(last.is_end_of_response);
    assert_eq!(last.token_count, Some(2));
    assert_eq!(fragments.first().and_then(|f| f.first_token_ms), None);
}

/// A processor that fails mid-reply ends the stream with an error, after
/// what it did produce: the client must not read a cut-off reply as whole.
#[tokio::test]
async fn a_failure_mid_stream_ends_it_with_an_error() {
    let svc = service(Fake::streaming(
        "shared",
        Stream::FailsAfterOne,
        Arc::default(),
    ));
    let mut items = collect(&svc, "hello").await;
    let last = items.pop().expect("a trailer");
    let status = last.expect_err("the stream must end in an error");
    assert_eq!(status.code(), tonic::Code::Internal);
    assert!(
        !status.message().contains("sk-live"),
        "{}",
        status.message()
    );
    assert_eq!(items.len(), 1);
    assert_eq!(items.pop().expect("one").expect("a fragment").text, "hello");
}

#[tokio::test]
async fn a_panic_mid_stream_ends_it_with_an_error() {
    let svc = service(Fake::streaming(
        "shared",
        Stream::PanicsAfterOne,
        Arc::default(),
    ));
    let mut items = collect(&svc, "hello").await;
    let status = items
        .pop()
        .expect("a trailer")
        .expect_err("the stream must end in an error");
    assert_eq!(status.code(), tonic::Code::Internal);
    assert!(
        !status.message().contains("panicked"),
        "{}",
        status.message()
    );
}

/// A client that goes away stops the processor: dropping the stream
/// cancels the token it was given.
#[tokio::test]
async fn dropping_the_stream_cancels_the_processor() {
    let cancelled = Arc::new(AtomicUsize::new(0));
    let svc = service(Fake::streaming(
        "shared",
        Stream::WaitsForCancel,
        Arc::clone(&cancelled),
    ));
    let mut stream = svc
        .process_stream(request("hello"))
        .await
        .expect("a stream")
        .into_inner();
    let first = stream.next().await.expect("one fragment").expect("ok");
    assert_eq!(first.text, "hello");
    drop(stream);

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while cancelled.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the processor saw the cancellation");
}

// ── GetInfo ─────────────────────────────────────────────────

#[tokio::test]
async fn info_names_the_processor_with_its_schema_and_values() {
    let values = serde_json::json!({ "model": "tiny", "temperature": 0.2 });
    let svc = TextProcessorServiceImpl::new(
        Fake::named("shared"),
        vec![ParamDescriptor::mutable_float(
            "temperature",
            "Temperature",
            "",
            0.0,
            2.0,
        )],
        values.as_object().expect("an object").clone(),
    );
    let info = svc
        .get_info(Request::new(proto::Empty {}))
        .await
        .expect("info")
        .into_inner();
    assert_eq!(info.name, "shared");
    assert_eq!(info.metadata.get("model").map(String::as_str), Some("tiny"));
    assert_eq!(
        info.metadata.get("temperature").map(String::as_str),
        Some("0.2")
    );
    assert_eq!(info.param_schema.len(), 1);
    assert_eq!(
        info.param_schema.first().map(|d| d.value_type.as_str()),
        Some("float")
    );
    assert!(format!("{svc:?}").contains("shared"));
}
