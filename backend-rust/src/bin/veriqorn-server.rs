//! Public API server binary. See `veriqorn_backend::server`.

use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    let probe = std::env::args_os()
        .nth(1)
        .is_some_and(|argument| argument == "--healthcheck");
    let (outcome, failure) = if probe {
        (veriqorn_backend::server::healthcheck(), "is not healthy")
    } else {
        (veriqorn_backend::server::run().await, "cannot run")
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // A database or a TLS error keeps its reason in the sources.
            let mut text = error.to_string();
            let mut source = error.source();
            while let Some(cause) = source {
                let cause_text = cause.to_string();
                if !text.contains(&cause_text) {
                    text.push_str(": ");
                    text.push_str(&cause_text);
                }
                source = cause.source();
            }
            eprintln!("veriqorn-server {failure}: {text}");
            ExitCode::FAILURE
        }
    }
}
