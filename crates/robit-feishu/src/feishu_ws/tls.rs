use std::sync::Arc;

use rustls::crypto::CryptoProvider;
use rustls::{ClientConfig, RootCertStore};

// delta (3) [provider]: upstream gates the fallback provider on its own cargo
// features; a vendored module has none, so the `compile_error!` gate is dropped and
// the aws-lc-rs branch below becomes the unconditional fallback. The merged
// workspace graph supplies `rustls/aws_lc_rs` through reqwest's `rustls` feature —
// measured, see VENDOR.md "provider 合并".

/// The TLS settings of the endpoint request and the WebSocket: the process's default
/// crypto provider when one is installed, else the one this crate's features pick. It is
/// named explicitly, so a dependency graph that enables both of rustls's providers cannot
/// leave rustls unable to choose.
pub fn config() -> Result<Arc<ClientConfig>, rustls::Error> {
    let provider = CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(provider()));
    let roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    Ok(Arc::new(
        ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ))
}

// delta (3) [provider]: upstream's `ring` fallback branch is gone — robit's graph
// compiles rustls with `aws_lc_rs` only.
fn provider() -> CryptoProvider {
    rustls::crypto::aws_lc_rs::default_provider()
}
