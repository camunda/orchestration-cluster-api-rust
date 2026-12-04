//! Guard (issue #250): SDK code must not pin TLS key-exchange groups, curves, cipher
//! suites or protocol versions. Pinning would silently disable the hybrid post-quantum key
//! exchange (X25519MLKEM768) that the TLS backend offers by default. Users can still supply
//! their own `reqwest::Client` (`CamundaOptions::with_http_client`); see README
//! "Post-quantum TLS".

use std::path::{Path, PathBuf};

/// Identifiers that configure groups, curves, cipher suites or TLS versions in rustls,
/// reqwest, native-tls or openssl.
const FORBIDDEN: &[&str] = &[
    "kx_groups",
    "NamedGroup",
    "SupportedKxGroup",
    "cipher_suites",
    "CipherSuite",
    "set_groups",
    "set_curves",
    "set_cipher_list",
    "set_ciphersuites",
    "min_tls_version",
    "max_tls_version",
    "min_protocol_version",
    "max_protocol_version",
    "with_protocol_versions",
    "tls_backend_preconfigured",
    "use_preconfigured_tls",
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn violations(source: &str) -> Vec<&'static str> {
    FORBIDDEN
        .iter()
        .copied()
        .filter(|needle| source.contains(needle))
        .collect()
}

#[test]
fn sdk_source_does_not_pin_tls_parameters() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    rust_files(&root.join("client/src"), &mut files);
    assert!(!files.is_empty());
    let mut found = Vec::new();
    for file in files {
        let source = std::fs::read_to_string(&file).unwrap();
        for v in violations(&source) {
            found.push(format!("{}: {v}", file.display()));
        }
    }
    assert!(
        found.is_empty(),
        "SDK code pins TLS parameters (this can disable post-quantum key exchange):\n{}",
        found.join("\n")
    );
}

/// Red case: the guard must flag real pinning code.
#[test]
fn guard_detects_pinning() {
    let pinned = "builder.max_tls_version(reqwest::tls::Version::TLS_1_2)";
    assert_eq!(violations(pinned), vec!["max_tls_version"]);
    let groups = "let mut p = default_provider(); p.kx_groups = vec![X25519];";
    assert_eq!(violations(groups), vec!["kx_groups"]);
    assert!(violations("reqwest::Client::builder().build()").is_empty());
}
