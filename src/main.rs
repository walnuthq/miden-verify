use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::Parser;
use miden_protocol::{
    account::AccountId,
    address::{Address, AddressId, NetworkId},
    note::NoteId,
};
use reqwest::{Client, StatusCode, header::RETRY_AFTER};
use serde::{Deserialize, Serialize};

/// CLI to verify Miden accounts & notes
#[derive(Parser, Debug)]
#[command(
    name = "miden-verify",
    version,
    about = "Verify Miden accounts & notes",
    long_about = None
)]
struct Args {
    /// Account address, account ID, or note ID to verify
    #[arg(value_name = "RESOURCE_ID")]
    resource_id: String,
    /// Network ID (mtst = testnet, mdev = devnet, mm = mainnet)
    #[arg(long, default_value = "mtst", value_name = "NETWORK_ID")]
    network_id: String,
    /// Top-level project directory containing the entrypoint package and its dependencies
    #[arg(long, default_value = ".", value_name = "PROJECT_PATH")]
    project_path: PathBuf,
    /// Entrypoint package (relative to PROJECT_PATH) identifying the main package
    #[arg(long, default_value = ".", value_name = "ENTRYPOINT")]
    entrypoint: String,
    /// Verifier API endpoint
    #[arg(
        long,
        default_value = "https://miden-source-code-verification-api-registry.walnut.dev",
        value_name = "VERIFIER_URL"
    )]
    verifier_url: String,
}

// --- Request / response types ---

/// Identifier of the client originating verification requests, recorded on the
/// verified account/note by the registry.
const SOURCE: &str = "miden-verify";

#[derive(Debug, Serialize)]
struct VerifyAccountRequestBody {
    #[serde(rename = "accountId")]
    account_id: String,
    files: BTreeMap<String, String>,
    entrypoint: String,
    source: String,
}

#[derive(Debug, Serialize)]
struct VerifyNoteRequestBody {
    #[serde(rename = "noteId")]
    note_id: String,
    files: BTreeMap<String, String>,
    entrypoint: String,
    source: String,
}

#[derive(Debug, Deserialize)]
struct VerifyResponse {
    verified: bool,
}

// --- Resource parsing ---

enum Resource {
    Account {
        network_id: Option<NetworkId>,
        account_id: AccountId,
    },
    Note(NoteId),
}

fn parse_resource_id(resource_id: &str) -> Result<Resource> {
    if let Ok((account_id, network_id)) = AccountId::parse(resource_id) {
        return Ok(Resource::Account {
            network_id,
            account_id,
        });
    }
    if let Ok((network_id, address)) = Address::decode(resource_id) {
        let AddressId::AccountId(account_id) = address.id() else {
            bail!("address '{}' does not contain an account ID", resource_id);
        };
        return Ok(Resource::Account {
            network_id: Some(network_id),
            account_id,
        });
    }
    if let Ok(note_id) = NoteId::try_from_hex(resource_id) {
        return Ok(Resource::Note(note_id));
    }
    bail!("'{}' is not a valid account address, account ID, or note ID", resource_id)
}

// --- Project file collection ---

const MANIFEST: &str = "miden-project.toml";

/// Returns the relative path rendered as a `/`-joined key, or `None` if any
/// component is not valid UTF-8.
fn relative_key(rel: &Path) -> Option<String> {
    let components =
        rel.components().map(|c| c.as_os_str().to_str()).collect::<Option<Vec<_>>>()?;
    Some(components.join("/"))
}

/// Decides whether a project-relative file path should be uploaded: every
/// `miden-project.toml` and every `*.masm` file, wherever it sits, since a
/// manifest's `[lib] path` can point anywhere in the tree. Directories are
/// pruned in [`collect_files`].
///
/// Keep in step with the web-verifier's `collect-project-files.ts` in
/// `walnuthq/miden-source-code-verification`.
fn is_included(rel: &Path) -> bool {
    let Some(file_name) = rel.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    file_name == MANIFEST || file_name.ends_with(".masm")
}

fn collect_files(dir: &Path, base: &Path, files: &mut BTreeMap<String, String>) -> Result<()> {
    let entries =
        fs::read_dir(dir).with_context(|| format!("failed to read directory {}", dir.display()))?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if file_type.is_dir() {
            // Skip build artifacts and hidden directories.
            if name == "target" || name.starts_with('.') {
                continue;
            }
            collect_files(&path, base, files)?;
        } else if file_type.is_file() {
            let rel = path.strip_prefix(base).expect("walked path must be under base");
            if is_included(rel) {
                let content = fs::read_to_string(&path)
                    .with_context(|| format!("failed to read {}", path.display()))?;
                if let Some(key) = relative_key(rel) {
                    files.insert(key, content);
                }
            }
        }
    }
    Ok(())
}

/// Walks `project_dir` and builds the map of project-relative file paths to
/// their UTF-8 contents that the verifier API expects in its `files` field.
fn build_files_map(project_dir: &Path) -> Result<BTreeMap<String, String>> {
    let mut files = BTreeMap::new();
    collect_files(project_dir, project_dir, &mut files)?;
    Ok(files)
}

/// Builds the files map for `project_dir` and checks, before any request, that
/// `<project_dir>/<entrypoint>` is a MASM project the verifier can take.
fn collect_project(project_dir: &Path, entrypoint: &str) -> Result<BTreeMap<String, String>> {
    let files = build_files_map(project_dir)?;
    let package_dir = match entrypoint {
        "." | "" => project_dir.to_path_buf(),
        _ => project_dir.join(entrypoint),
    };
    let has_masm = files.keys().any(|key| key.ends_with(".masm"));
    if package_dir.join("Cargo.toml").is_file() && !has_masm {
        bail!(
            "{} is a Rust project: Rust projects are no longer supported, see the README",
            package_dir.display()
        );
    }
    if !package_dir.join(MANIFEST).is_file() {
        bail!("no {} found in {}", MANIFEST, package_dir.display());
    }
    Ok(files)
}

// --- Verification ---

/// What the verifier answered.
#[derive(Debug, PartialEq, Eq)]
enum Verification {
    /// The package matches on-chain and the registry recorded it.
    Verified,
    /// The package matches on-chain, but the registry already holds a record
    /// for it, so nothing new was recorded.
    AlreadyVerified,
    /// The package does not match on-chain.
    NotVerified,
}

/// How many times a request the verifier answered `503` is sent again.
///
/// Keep in step with the web-verifier's `MAX_BUSY_RETRIES`, and the wait below
/// with `retryAfterSeconds`, both in `walnuthq/miden-source-code-verification`.
const MAX_BUSY_RETRIES: u32 = 3;
const DEFAULT_RETRY_AFTER_SECONDS: u64 = 30;
const MAX_RETRY_AFTER_SECONDS: u64 = 120;

/// The seconds to wait before sending a request again, read from a
/// `Retry-After` header within bounds: a missing or odd one waits half a
/// minute, and a long one no more than two.
fn retry_after_seconds(header: Option<&str>) -> u64 {
    match header.and_then(|value| value.trim().parse::<f64>().ok()) {
        Some(seconds) if seconds.is_finite() && seconds >= 1.0 => {
            (seconds.ceil() as u64).min(MAX_RETRY_AFTER_SECONDS)
        }
        _ => DEFAULT_RETRY_AFTER_SECONDS,
    }
}

/// The `error` string of the verifier's JSON error body, or the body itself
/// when it is something else (an error page from a proxy in front of it).
fn error_message(body: &str) -> String {
    #[derive(Deserialize)]
    struct ErrorBody {
        error: String,
    }
    match serde_json::from_str::<ErrorBody>(body) {
        Ok(ErrorBody { error }) => error,
        Err(_) => body.trim().to_string(),
    }
}

/// Posts a verification request, waiting out a busy verifier with a sleep.
async fn post_verify<B: Serialize + ?Sized>(
    client: &Client,
    url: &str,
    body: &B,
) -> Result<Verification> {
    post_verify_with(client, url, body, async |seconds| {
        eprintln!("Verifier is busy, retrying in {seconds} seconds...");
        tokio::time::sleep(Duration::from_secs(seconds)).await;
    })
    .await
}

/// Posts a verification request.
///
/// - `503`: the compiler is busy or verifications are paused, and nothing was verified. The same
///   request is sent again after `wait` has spent the `Retry-After`, up to [`MAX_BUSY_RETRIES`]
///   times.
/// - `409 Conflict`: answered only after the uploaded package has been assembled and has matched
///   on-chain, when the record already exists. That counts as a match.
/// - `429`: too many verifications from this address. It is not sent again: every request counts
///   against the limit.
async fn post_verify_with<B: Serialize + ?Sized>(
    client: &Client,
    url: &str,
    body: &B,
    wait: impl AsyncFn(u64),
) -> Result<Verification> {
    let mut retries = 0;
    let response = loop {
        let response = client
            .post(url)
            .json(body)
            .send()
            .await
            .context("failed to send verification request")?;
        if response.status() != StatusCode::SERVICE_UNAVAILABLE || retries == MAX_BUSY_RETRIES {
            break response;
        }
        retries += 1;
        let retry_after = response.headers().get(RETRY_AFTER).and_then(|value| value.to_str().ok());
        wait(retry_after_seconds(retry_after)).await;
    };
    let status = response.status();
    if status == StatusCode::CONFLICT {
        return Ok(Verification::AlreadyVerified);
    }
    if !status.is_success() {
        let retry_after = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let text = response.text().await.unwrap_or_default();
        let message = error_message(&text);
        if status == StatusCode::TOO_MANY_REQUESTS {
            bail!(
                "verifier returned {}: {} (retry in {} seconds)",
                status,
                message,
                retry_after_seconds(retry_after.as_deref())
            );
        }
        bail!("verifier returned {}: {}", status, message);
    }
    let VerifyResponse { verified } =
        response.json().await.context("failed to parse verifier response")?;
    Ok(if verified {
        Verification::Verified
    } else {
        Verification::NotVerified
    })
}

async fn verify_account_component(
    client: &Client,
    network_id: &NetworkId,
    account_id: &AccountId,
    project_dir: &Path,
    entrypoint: &str,
    verifier_url: &str,
) -> Result<Verification> {
    println!(
        "Verifying account {} on network {}, project: {}, entrypoint: {}",
        account_id,
        network_id,
        project_dir.display(),
        entrypoint
    );
    let body = VerifyAccountRequestBody {
        account_id: account_id.to_hex(),
        files: collect_project(project_dir, entrypoint)?,
        entrypoint: entrypoint.to_string(),
        source: SOURCE.to_string(),
    };
    let url = format!("{}/v1/{}/verified-accounts", verifier_url, network_id.as_str());
    post_verify(client, &url, &body).await
}

async fn verify_note(
    client: &Client,
    network_id: &NetworkId,
    note_id: &NoteId,
    project_dir: &Path,
    entrypoint: &str,
    verifier_url: &str,
) -> Result<Verification> {
    println!(
        "Verifying note {} on network {}, project: {}, entrypoint: {}",
        note_id,
        network_id,
        project_dir.display(),
        entrypoint
    );
    let body = VerifyNoteRequestBody {
        note_id: note_id.to_hex(),
        files: collect_project(project_dir, entrypoint)?,
        entrypoint: entrypoint.to_string(),
        source: SOURCE.to_string(),
    };
    let url = format!("{}/v1/{}/verified-notes", verifier_url, network_id.as_str());
    post_verify(client, &url, &body).await
}

#[tokio::main]
async fn main() -> Result<ExitCode> {
    let args = Args::parse();

    let fallback_network_id = NetworkId::new(&args.network_id).context("invalid --network-id")?;

    let project_dir = args.project_path.as_path();
    if !project_dir.is_dir() {
        bail!("'{}' is not a directory", project_dir.display());
    }

    let client = Client::new();

    let (verification, kind) = match parse_resource_id(&args.resource_id)? {
        Resource::Account {
            network_id,
            account_id,
        } => {
            let network_id = network_id.unwrap_or(fallback_network_id);
            let verification = verify_account_component(
                &client,
                &network_id,
                &account_id,
                project_dir,
                &args.entrypoint,
                &args.verifier_url,
            )
            .await?;
            (verification, "Account component")
        }
        Resource::Note(note_id) => {
            let verification = verify_note(
                &client,
                &fallback_network_id,
                &note_id,
                project_dir,
                &args.entrypoint,
                &args.verifier_url,
            )
            .await?;
            (verification, "Note script")
        }
    };

    match verification {
        Verification::Verified => {
            println!("{} successfully verified", kind);
            Ok(ExitCode::SUCCESS)
        }
        Verification::AlreadyVerified => {
            println!("{} already verified (source matches, nothing new recorded)", kind);
            Ok(ExitCode::SUCCESS)
        }
        Verification::NotVerified => {
            eprintln!("{} could not be verified", kind);
            Ok(ExitCode::FAILURE)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("project-template")
    }

    /// Temporary project tree, removed on drop.
    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str, files: &[(&str, &str)]) -> Self {
            let root =
                std::env::temp_dir().join(format!("miden-verify-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            for (rel, content) in files {
                let path = root.join(rel);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, content).unwrap();
            }
            Self(root)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn single_package_root() {
        let dir = template_dir().join("counter-contract");
        let files = build_files_map(&dir).expect("build_files_map");

        let keys: Vec<&str> = files.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec!["counter_contract.masm", "miden-project.toml"],
            "unexpected file set for single-package project_path"
        );

        // Contents are read verbatim from disk.
        let expected = fs::read_to_string(dir.join("counter_contract.masm")).unwrap();
        assert_eq!(files["counter_contract.masm"], expected);
        assert!(!files["miden-project.toml"].is_empty());
    }

    #[test]
    fn multi_package_root() {
        let dir = template_dir();
        let files = build_files_map(&dir).expect("build_files_map");

        let keys: Vec<&str> = files.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec![
                "counter-contract/counter_contract.masm",
                "counter-contract/miden-project.toml",
                "counter-note/counter_note.masm",
                "counter-note/miden-project.toml",
            ],
            "unexpected file set for multi-package project_path"
        );
        collect_project(&dir, "counter-note").expect("counter-note is a MASM project");
    }

    #[test]
    fn includes_masm_anywhere_and_excludes_rust_artifacts_and_hidden_files() {
        let fixture = Fixture::new(
            "collect",
            &[
                ("miden-project.toml", "[package]"),
                ("lib.masm", "# root"),
                ("asm/nested/util.masm", "# nested"),
                ("src/main.masm", "# src"),
                ("Cargo.toml", "[package]"),
                ("Cargo.lock", "version = 4"),
                ("build.rs", "fn main() {}"),
                ("rust-toolchain.toml", "[toolchain]"),
                ("src/lib.rs", "// lib"),
                (".cargo/config.toml", "[build]"),
                (".hidden/hidden.masm", "# hidden"),
                ("README.md", "# readme"),
                (".DS_Store", ""),
                ("target/out/miden-project.toml", "[package]"),
                ("target/out/lib.masm", "# built"),
            ],
        );
        let files = build_files_map(&fixture.0).expect("build_files_map");

        let keys: Vec<&str> = files.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec!["asm/nested/util.masm", "lib.masm", "miden-project.toml", "src/main.masm"],
            "unexpected file set"
        );
        assert_eq!(files["asm/nested/util.masm"], "# nested");
    }

    #[test]
    fn refuses_entrypoint_without_manifest() {
        let fixture = Fixture::new(
            "no-manifest",
            &[("pkg/miden-project.toml", "[package]"), ("pkg/lib.masm", "# lib")],
        );
        let err = collect_project(&fixture.0, ".").expect_err("no manifest at the root");
        assert!(err.to_string().contains("no miden-project.toml found in"), "{err}");
        collect_project(&fixture.0, "pkg").expect("manifest under the entrypoint");
    }

    #[test]
    fn refuses_rust_project() {
        // A project from the Rust compiler era: a manifest, but no MASM sources.
        let fixture = Fixture::new(
            "rust",
            &[
                ("Cargo.toml", "[package]"),
                ("miden-project.toml", "[package]"),
                ("src/lib.rs", "// lib"),
            ],
        );
        let err = collect_project(&fixture.0, ".").expect_err("Rust project");
        assert!(err.to_string().contains("Rust projects are no longer supported"), "{err}");

        // Without a manifest it is still reported as a Rust project.
        let fixture = Fixture::new("rust-no-manifest", &[("Cargo.toml", "[package]")]);
        let err = collect_project(&fixture.0, ".").expect_err("Rust project");
        assert!(err.to_string().contains("Rust projects are no longer supported"), "{err}");
    }

    /// Serves the canned HTTP responses on a local port, one per connection
    /// and in order, and returns its URL. A response is a status line, its
    /// extra header lines (each ending in `\r\n`) and a body.
    fn serve(responses: Vec<(&'static str, &'static str, &'static str)>) -> String {
        serve_capturing(responses).0
    }

    /// As [`serve`], and also hands over each request it got: its request line
    /// and its body.
    fn serve_capturing(
        responses: Vec<(&'static str, &'static str, &'static str)>,
    ) -> (String, std::sync::mpsc::Receiver<(String, String)>) {
        use std::io::{BufRead, BufReader, Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (requests, received) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for (status_line, headers, body) in responses {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream);
                let mut request_line = String::new();
                reader.read_line(&mut request_line).unwrap();
                // Read the whole request before answering, so the client sees no reset.
                let mut content_length = 0;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        content_length = value.trim().parse().unwrap();
                    }
                }
                let mut request_body = vec![0; content_length];
                reader.read_exact(&mut request_body).unwrap();
                let _ = requests.send((
                    request_line.trim_end().to_string(),
                    String::from_utf8(request_body).unwrap(),
                ));
                let response = format!(
                    "HTTP/1.1 {status_line}\r\n{headers}content-type:                      \
                     application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                reader.get_mut().write_all(response.as_bytes()).unwrap();
            }
        });
        (url, received)
    }

    /// Serves one canned HTTP response on a local port and returns its URL.
    fn serve_once(status_line: &'static str, body: &'static str) -> String {
        serve(vec![(status_line, "", body)])
    }

    /// The request the registry's `POST /v1/{networkId}/verified-accounts`
    /// reads: the route, and a body of `accountId` (`0x` and 30 hex digits,
    /// also when an address was given), `files`, `entrypoint` and `source`.
    #[tokio::test]
    async fn account_request_is_what_the_registry_reads() {
        let dir = template_dir().join("counter-contract");
        for resource_id in
            ["0x2d719c50f6bfa3113cb6960d5ba6d7", "mtst1aqkhr8zs76l6xyfuk6tq6kax6uuts82p"]
        {
            let Resource::Account { account_id, .. } = parse_resource_id(resource_id).unwrap()
            else {
                panic!("expected an account resource");
            };
            let (url, requests) = serve_capturing(vec![("200 OK", "", r#"{"verified":true}"#)]);
            let network_id = NetworkId::new("mtst").unwrap();
            let verification =
                verify_account_component(&Client::new(), &network_id, &account_id, &dir, ".", &url)
                    .await
                    .expect("verification request");
            assert_eq!(verification, Verification::Verified);

            let (request_line, body) = requests.recv().unwrap();
            assert_eq!(request_line, "POST /v1/mtst/verified-accounts HTTP/1.1");
            let body: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(
                body,
                serde_json::json!({
                    "accountId": "0x2d719c50f6bfa3113cb6960d5ba6d7",
                    "files": {
                        "counter_contract.masm":
                            fs::read_to_string(dir.join("counter_contract.masm")).unwrap(),
                        "miden-project.toml":
                            fs::read_to_string(dir.join("miden-project.toml")).unwrap(),
                    },
                    "entrypoint": ".",
                    "source": "miden-verify",
                })
            );
        }
    }

    /// The same for `POST /v1/{networkId}/verified-notes`: `noteId` is `0x`
    /// and 64 hex digits.
    #[tokio::test]
    async fn note_request_is_what_the_registry_reads() {
        const NOTE_ID: &str = "0xa1eebb1da617de82a9b3fdc8d7151c2e1161ea9f76834981d8914fa97086685f";
        let dir = template_dir();
        let Resource::Note(note_id) = parse_resource_id(NOTE_ID).unwrap() else {
            panic!("expected a note resource");
        };
        let (url, requests) = serve_capturing(vec![("200 OK", "", r#"{"verified":false}"#)]);
        let network_id = NetworkId::new("mdev").unwrap();
        let verification =
            verify_note(&Client::new(), &network_id, &note_id, &dir, "counter-note", &url)
                .await
                .expect("verification request");
        assert_eq!(verification, Verification::NotVerified);

        let (request_line, body) = requests.recv().unwrap();
        assert_eq!(request_line, "POST /v1/mdev/verified-notes HTTP/1.1");
        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(body["noteId"], NOTE_ID);
        assert_eq!(body["entrypoint"], "counter-note");
        assert_eq!(body["source"], "miden-verify");
        let mut paths: Vec<&str> =
            body["files"].as_object().unwrap().keys().map(String::as_str).collect();
        paths.sort();
        assert_eq!(
            paths,
            vec![
                "counter-contract/counter_contract.masm",
                "counter-contract/miden-project.toml",
                "counter-note/counter_note.masm",
                "counter-note/miden-project.toml",
            ]
        );
        assert_eq!(body.as_object().unwrap().len(), 4, "no field the registry doesn't read");
    }

    #[tokio::test]
    async fn conflict_counts_as_already_verified() {
        let url = serve_once("409 Conflict", r#"{"error":"note already verified"}"#);
        let verification = post_verify(&Client::new(), &url, &()).await.expect("post_verify");
        assert_eq!(verification, Verification::AlreadyVerified);
    }

    #[tokio::test]
    async fn verified_flag_is_read_from_the_response() {
        let url = serve_once("200 OK", r#"{"verified":true}"#);
        let verification = post_verify(&Client::new(), &url, &()).await.expect("post_verify");
        assert_eq!(verification, Verification::Verified);

        let url = serve_once("200 OK", r#"{"verified":false}"#);
        let verification = post_verify(&Client::new(), &url, &()).await.expect("post_verify");
        assert_eq!(verification, Verification::NotVerified);
    }

    #[tokio::test]
    async fn other_errors_are_reported() {
        let url = serve_once("400 Bad Request", r#"{"error":"no miden-project.toml"}"#);
        let err = post_verify(&Client::new(), &url, &()).await.expect_err("400");
        assert!(err.to_string().contains("verifier returned 400"), "{err}");
    }

    #[tokio::test]
    async fn error_string_is_reported_alone() {
        let url = serve_once("400 Bad Request", r#"{"error":"invalid accountId"}"#);
        let err = post_verify(&Client::new(), &url, &()).await.expect_err("400");
        assert_eq!(err.to_string(), "verifier returned 400 Bad Request: invalid accountId");

        // An error page from a proxy is reported as it is.
        let url = serve_once("502 Bad Gateway", "bad gateway\n");
        let err = post_verify(&Client::new(), &url, &()).await.expect_err("502");
        assert_eq!(err.to_string(), "verifier returned 502 Bad Gateway: bad gateway");
    }

    #[test]
    fn retry_after_is_read_within_bounds() {
        assert_eq!(retry_after_seconds(Some("7")), 7);
        assert_eq!(retry_after_seconds(Some("1.2")), 2);
        assert_eq!(retry_after_seconds(Some("600")), 120);
        assert_eq!(retry_after_seconds(None), 30);
        assert_eq!(retry_after_seconds(Some("0")), 30);
        assert_eq!(retry_after_seconds(Some("-5")), 30);
        assert_eq!(retry_after_seconds(Some("Wed, 21 Oct 2026 07:28:00 GMT")), 30);
    }

    const BUSY: (&str, &str, &str) = (
        "503 Service Unavailable",
        "retry-after: 7\r\n",
        r#"{"error":"verifications are paused, retry later"}"#,
    );

    /// Posts to `url`, recording the waits instead of sleeping.
    async fn post_recording_waits(url: &str) -> (Result<Verification>, Vec<u64>) {
        let waits = std::cell::RefCell::new(Vec::new());
        let result = post_verify_with(&Client::new(), url, &(), async |seconds| {
            waits.borrow_mut().push(seconds)
        })
        .await;
        (result, waits.into_inner())
    }

    #[tokio::test]
    async fn busy_verifier_is_retried_after_its_retry_after() {
        let url = serve(vec![BUSY, BUSY, ("200 OK", "", r#"{"verified":true}"#)]);
        let (result, waits) = post_recording_waits(&url).await;
        assert_eq!(result.expect("post_verify"), Verification::Verified);
        assert_eq!(waits, vec![7, 7]);
    }

    #[tokio::test]
    async fn busy_verifier_is_given_up_on_after_three_retries() {
        // Four responses: a fifth request would find nothing listening.
        let url = serve(vec![BUSY, BUSY, BUSY, BUSY]);
        let (result, waits) = post_recording_waits(&url).await;
        let err = result.expect_err("still busy");
        assert_eq!(
            err.to_string(),
            "verifier returned 503 Service Unavailable: verifications are paused, retry later"
        );
        assert_eq!(waits, vec![7, 7, 7]);
    }

    #[tokio::test]
    async fn rate_limited_request_is_not_retried() {
        let url = serve(vec![(
            "429 Too Many Requests",
            "retry-after: 42\r\n",
            r#"{"error":"too many verifications, retry later"}"#,
        )]);
        let (result, waits) = post_recording_waits(&url).await;
        let err = result.expect_err("429");
        assert_eq!(
            err.to_string(),
            "verifier returned 429 Too Many Requests: too many verifications, retry later (retry \
             in 42 seconds)"
        );
        assert!(waits.is_empty());
    }

    /// End-to-end check against a locally running verifier.
    ///
    /// Ignored by default because it requires a verifier listening on
    /// `http://localhost:8081`. Run it explicitly with:
    /// `cargo test verifies_account_against_local_verifier -- --ignored`
    #[tokio::test]
    #[ignore = "requires a local verifier running at http://localhost:8081"]
    async fn verifies_account_against_local_verifier() {
        let project_dir = template_dir().join("counter-contract");
        let network_id = NetworkId::new("mtst").expect("network id");

        let Resource::Account { account_id, .. } =
            parse_resource_id("0x2d719c50f6bfa3113cb6960d5ba6d7").expect("parse resource id")
        else {
            panic!("expected an account resource");
        };

        let result = verify_account_component(
            &Client::new(),
            &network_id,
            &account_id,
            &project_dir,
            ".",
            "http://localhost:8081",
        )
        .await;
        let verification = result.expect("verification request");

        assert_ne!(
            verification,
            Verification::NotVerified,
            "account should be verified by the local verifier"
        );
    }

    /// End-to-end check of note verification against a locally running verifier.
    ///
    /// Ignored by default because it requires a verifier listening on
    /// `http://localhost:8081`. Run it explicitly with:
    /// `cargo test verifies_note_against_local_verifier -- --ignored`
    #[tokio::test]
    #[ignore = "requires a local verifier running at http://localhost:8081"]
    async fn verifies_note_against_local_verifier() {
        let project_dir = template_dir();
        let network_id = NetworkId::new("mtst").expect("network id");

        let Resource::Note(note_id) =
            parse_resource_id("0xa1eebb1da617de82a9b3fdc8d7151c2e1161ea9f76834981d8914fa97086685f")
                .expect("parse resource id")
        else {
            panic!("expected a note resource");
        };

        let result = verify_note(
            &Client::new(),
            &network_id,
            &note_id,
            &project_dir,
            "counter-note",
            "http://localhost:8081",
        )
        .await;
        let verification = result.expect("verification request");

        assert_ne!(
            verification,
            Verification::NotVerified,
            "note should be verified by the local verifier"
        );
    }
}
