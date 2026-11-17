use tonic::{transport::Server, Request, Response, Status};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

pub mod reverse {
    tonic::include_proto!("reverse");
}

use reverse::reverser_server::{Reverser, ReverserServer};
use reverse::{ReverseRequest, ReverseResponse, Blob};

#[derive(Debug, Default)]
pub struct MyReverser {}

#[tonic::async_trait]
impl Reverser for MyReverser {
    type ReverseStringsStream = ReceiverStream<Result<ReverseResponse, Status>>;
    type MirrorStream = ReceiverStream<Result<Blob, Status>>;

    async fn reverse_string(
        &self,
        request: Request<ReverseRequest>,
    ) -> Result<Response<ReverseResponse>, Status> {
        let input = request.into_inner().input;
        let output = input.chars().rev().collect();

        let reply = ReverseResponse { output };

        Ok(Response::new(reply))
    }

    async fn reverse_strings(
        &self,
        request: Request<tonic::Streaming<ReverseRequest>>,
    ) -> Result<Response<Self::ReverseStringsStream>, Status> {
        let mut stream = request.into_inner();
        let (tx, rx) = tokio::sync::mpsc::channel(4);

        tokio::spawn(async move {
            while let Some(result) = stream.next().await {
                match result {
                    Ok(req) => {
                        let input = req.input;
                        let output = input.chars().rev().collect();
                        let reply = ReverseResponse { output };
                        if tx.send(Ok(reply)).await.is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        if tx.send(Err(Status::internal(e.to_string()))).await.is_err() {
                            break;
                        }
                        break;
                    }
                }
            }
        });

        let output_stream = ReceiverStream::new(rx);
        Ok(Response::new(output_stream))
    }

    async fn mirror(
        &self,
        request: Request<tonic::Streaming<Blob>>,
    ) -> Result<Response<Self::MirrorStream>, Status> {
        let mut stream = request.into_inner();
        let (tx, rx) = tokio::sync::mpsc::channel(4);

        tokio::spawn(async move {
            while let Some(result) = stream.next().await {
                match result {
                    Ok(req) => {
                        let reply = req;
                        if tx.send(Ok(reply)).await.is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        if tx.send(Err(Status::internal(e.to_string()))).await.is_err() {
                            break;
                        }
                        break;
                    }
                }
            }
        });

        let output_stream = ReceiverStream::new(rx);
        Ok(Response::new(output_stream))
    }

}

// See dns-service/src/main.rs's install_graceful_shutdown for why this is needed: a
// server killed by a plain SIGTERM never gets to flush coverage-instrumentation data
// via Rust's normal atexit path, so it always reports 0% coverage under `cargo
// llvm-cov` regardless of what actually ran.
fn install_graceful_shutdown() {
    std::thread::spawn(|| {
        let mut signals = signal_hook::iterator::Signals::new([signal_hook::consts::SIGTERM])
            .expect("failed to register SIGTERM handler");
        signals.forever().next();
        std::process::exit(0);
    });
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    install_graceful_shutdown();

    // Bind to an OS-assigned free port rather than a fixed one, so several instances of
    // this server (e.g. concurrent `cargo test` runs) never collide over the same port.
    let listener = tokio::net::TcpListener::bind("[::1]:0").await?;
    let port = listener.local_addr()?.port();
    let reverser = MyReverser::default();

    // Use the path relative to the manifest directory
    let descriptor_set = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/proto/reverse_descriptor.bin"));

    // Create the reflection service
    let reflection_service = tonic_reflection::server::Builder::configure()
        .register_encoded_file_descriptor_set(descriptor_set)
        .build_v1()?;

    // The one and only thing ever written to stdout: tests/system.rs reads exactly this
    // one line to learn which port got chosen and to know the socket is bound and ready
    // to accept connections.
    println!("{}", port);
    use std::io::Write;
    std::io::stdout().flush()?;

    Server::builder()
        .add_service(ReverserServer::new(reverser))
        .add_service(reflection_service)
        .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
        .await?;

    Ok(())
}
