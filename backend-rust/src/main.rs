//! Internal sidecar binary. See `veriqorn_backend::sidecar`.

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    veriqorn_backend::sidecar::run().await
}
