use std::fs::File;
use std::io::{self, BufReader};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::{Router, extract::ConnectInfo};
use hyper::{Request, body::Incoming, service::service_fn};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder;
use rustls::ServerConfig;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};
use tokio_rustls::TlsAcceptor;
use tower::ServiceExt;

pub fn load_tls_config(cert_path: &Path, key_path: &Path) -> Result<Arc<ServerConfig>> {
    let cert_file = File::open(cert_path).with_context(|| {
        format!("failed to open TLS certificate chain {}", cert_path.display())
    })?;
    let key_file = File::open(key_path)
        .with_context(|| format!("failed to open TLS private key {}", key_path.display()))?;
    let certs = rustls_pemfile::certs(&mut BufReader::new(cert_file))
        .collect::<io::Result<Vec<_>>>()
        .with_context(|| format!("failed to read TLS certificate chain {}", cert_path.display()))?;
    anyhow::ensure!(
        !certs.is_empty(),
        "no certificates in {}",
        cert_path.display()
    );
    let key = rustls_pemfile::private_key(&mut BufReader::new(key_file))
        .with_context(|| format!("failed to read TLS private key {}", key_path.display()))?
        .with_context(|| format!("no private key in {}", key_path.display()))?;

    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let mut config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("invalid TLS certificate chain or private key")?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

pub async fn serve_https(
    listener: TcpListener,
    tls_config: Arc<ServerConfig>,
    app: Router,
    mut shutdown: broadcast::Receiver<()>,
) -> Result<()> {
    let acceptor = TlsAcceptor::from(tls_config);
    // Each connection holds a receiver until its handshake or HTTP drain finishes.
    let (drain, _) = watch::channel(());
    let result = loop {
        let (stream, peer_addr) = tokio::select! {
            biased;
            _ = shutdown.recv() => break Ok(()),
            accepted = listener.accept() => match accepted {
                Ok(peer) => peer,
                Err(e) if matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionAborted
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::Interrupted
                ) => continue,
                Err(e) => break Err(e),
            },
        };
        let mut draining = drain.subscribe();
        let acceptor = acceptor.clone();
        let app = app.clone();
        tokio::spawn(async move {
            let tls = tokio::select! {
                _ = draining.changed() => return,
                result = acceptor.accept(stream) => match result {
                    Ok(tls) => tls,
                    Err(error) => {
                        tracing::debug!(%peer_addr, %error, "TLS handshake failed");
                        return;
                    }
                },
            };
            let service = service_fn(move |mut req: Request<Incoming>| {
                req.extensions_mut().insert(ConnectInfo(peer_addr));
                app.clone().oneshot(req)
            });
            let builder = Builder::new(TokioExecutor::new());
            let conn = builder.serve_connection_with_upgrades(TokioIo::new(tls), service);
            tokio::pin!(conn);
            let result = tokio::select! {
                result = &mut conn => result,
                _ = draining.changed() => {
                    conn.as_mut().graceful_shutdown();
                    conn.await
                }
            };
            if let Err(error) = result {
                tracing::debug!(%peer_addr, %error, "HTTPS connection failed");
            }
        });
    };
    drop(listener);
    let _ = drain.send(());
    drain.closed().await;
    result.context("failed to accept HTTPS connection")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_tls_files_report_role_and_path() {
        let readable = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let missing = readable.with_file_name("nonexistent-tls-test.pem");
        for (cert, key, role) in [
            (&missing, &readable, "certificate chain"),
            (&readable, &missing, "private key"),
        ] {
            let error = load_tls_config(cert, key).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("failed to open TLS {role} {}", missing.display())
            );
            assert_eq!(
                error.downcast_ref::<io::Error>().unwrap().kind(),
                io::ErrorKind::NotFound
            );
        }
    }
}
