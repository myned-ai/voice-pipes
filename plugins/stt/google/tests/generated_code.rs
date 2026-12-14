//! The committed client is what the proto generates today.
//!
//! After editing `proto/google_speech_v2.proto`, or updating `tonic-build`,
//! rewrite the client with:
//!
//! ```sh
//! UPDATE_GENERATED=1 cargo test -p voice-pipes-stt-google --features proto-check --test generated_code
//! ```
//!
//! The file switches itself on rather than through a `[[test]]` entry: the
//! image build copies the manifests without the tests, and cargo refuses a
//! manifest that names a missing one.
#![cfg(feature = "proto-check")]

use std::path::Path;

const FILE: &str = "google.cloud.speech.v2.rs";

#[test]
fn the_committed_client_matches_the_proto() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = tempfile::tempdir().unwrap();
    let mut prost = tonic_build::Config::new();
    prost.protoc_executable(
        protoc_bin_vendored::protoc_bin_path().expect("no vendored protoc for this platform"),
    );
    tonic_build::configure()
        .build_server(true)
        .build_client(true)
        .emit_rerun_if_changed(false)
        .out_dir(out.path())
        .compile_protos_with_config(
            prost,
            &[root.join("proto/google_speech_v2.proto")],
            &[
                root.join("proto"),
                protoc_bin_vendored::include_path().unwrap(),
            ],
        )
        .expect("failed to compile proto/google_speech_v2.proto");

    let generated = std::fs::read_to_string(out.path().join(FILE)).unwrap();
    let committed = root.join("src/generated").join(FILE);
    if std::env::var_os("UPDATE_GENERATED").is_some() {
        std::fs::write(&committed, &generated).unwrap();
        return;
    }
    // A Windows checkout may have turned the line endings into CRLF.
    let current = std::fs::read_to_string(&committed)
        .unwrap()
        .replace("\r\n", "\n");
    assert!(
        current == generated,
        "{} is out of date; see the top of this test for the command that rewrites it",
        committed.display()
    );
}
