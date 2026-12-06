//! The listening socket: HTTP/1.1, one task per connection.
//!
//! HTTP/1.1 only, on purpose — the Node gateway speaks nothing else, so a client that works
//! there behaves identically here, and SSE has no h2 flow-control surprises.

use std::convert::Infallible;
use std::sync::Arc;

use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;

use crate::log;
use crate::state::Gateway;

pub async fn serve(gw: Arc<Gateway>, host: &str, port: u16) -> std::io::Result<()> {
    let listener = TcpListener::bind((host, port)).await?;
    log::info(&format!("listening on http://{host}:{port}"));
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                log::err(&format!("accept failed: {e}"));
                continue;
            }
        };
        let io = TokioIo::new(stream);
        let gw = gw.clone();
        tokio::spawn(async move {
            let service = service_fn(move |req| {
                let gw = gw.clone();
                async move { Ok::<_, Infallible>(gw.handle(req).await) }
            });
            if let Err(e) = hyper::server::conn::http1::Builder::new().serve_connection(io, service).await {
                // A client that disappears mid-response is normal, not an incident.
                let text = e.to_string();
                if !text.contains("connection reset") && !text.contains("broken pipe") {
                    log::err(&format!("connection {peer} ended: {text}"));
                }
            }
        });
    }
}
