//! runes-tui: the terminal UI for runes. runes starts it with the terminal and a
//! socket path in `RUNES_SOCKET`; it never talks to the model or runs tools itself.

mod client;
mod commands;
mod tui;

use anyhow::{Context, Result};

const NOT_STARTED_BY_RUNES: &str = "runes-tui is started by runes. Run:
  runes --ui runes-tui
or set { \"ui\": [\"runes-tui\"] } in ~/.runes/config.json and run `runes`.";

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    if let Some(arg) = std::env::args().nth(1) {
        if arg == "-h" || arg == "--help" {
            println!("{}", commands::HELP);
            return Ok(());
        }
        anyhow::bail!("unknown argument `{arg}` (runes-tui takes no options; try --help)");
    }
    let Some(path) = std::env::var_os("RUNES_SOCKET") else {
        eprintln!("{NOT_STARTED_BY_RUNES}");
        std::process::exit(1);
    };
    let stream = tokio::net::UnixStream::connect(&path)
        .await
        .with_context(|| format!("connecting to runes at {}", path.to_string_lossy()))?;
    let (client, incoming) = client::Client::start(stream);
    tui::run(client, incoming).await?;
    // The terminal reader thread blocks on input; don't wait for it.
    std::process::exit(0)
}
