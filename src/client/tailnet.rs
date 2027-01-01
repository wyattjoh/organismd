//! `organismctl tailnet`: what the tailnet needs from its operator.

use std::path::Path;

use clap::Subcommand;

#[derive(Subcommand)]
pub enum Command {
    /// Print the tailnet policy the committed Apps need, to review and paste.
    /// Sends nothing to Tailscale.
    Policy,
}

pub async fn run(socket: &Path, command: Command) -> anyhow::Result<()> {
    match command {
        Command::Policy => {
            let body = super::get(socket, "/tailnet/policy").await?;
            print!("{}", String::from_utf8_lossy(&body));
        }
    }
    Ok(())
}
