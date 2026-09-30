//! organismctl's side of the Unix-socket API.

use std::path::Path;

use anyhow::{Context, bail};
use hyper::Method;
use serde::Deserialize;
use tokio::net::UnixStream;

#[derive(Deserialize)]
struct Status {
    apps: Vec<App>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct App {
    name: String,
    hosts: Vec<String>,
    deleting: bool,
    nodes: Vec<Node>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Node {
    name: String,
    pid: u32,
    public_port: u16,
    internal_port: Option<u16>,
    running: bool,
    error: Option<String>,
}

pub async fn status(socket: &Path, json: bool) -> anyhow::Result<()> {
    let body = get(socket, "/status").await?;
    if json {
        println!("{}", String::from_utf8_lossy(&body));
        return Ok(());
    }
    let status: Status = serde_json::from_slice(&body).context("decode the status")?;
    print!("{}", render(&status));
    Ok(())
}

async fn get(socket: &Path, path: &str) -> anyhow::Result<bytes::Bytes> {
    let stream = UnixStream::connect(socket).await.with_context(|| {
        format!(
            "connect to organismd at {}; is `organismctl daemon` running?",
            socket.display()
        )
    })?;
    let (status, body) = crate::http::request(stream, Method::GET, "organismd", path, None).await?;
    if !status.is_success() {
        bail!(
            "organismd answered {status}: {}",
            String::from_utf8_lossy(&body)
        );
    }
    Ok(body)
}

fn render(status: &Status) -> String {
    if status.apps.is_empty() {
        return "No Apps.\n".to_string();
    }
    let mut rows = vec![
        [
            "APP", "HOSTS", "NODE", "PID", "PUBLIC", "INTERNAL", "RUNNING",
        ]
        .map(String::from),
    ];
    for app in &status.apps {
        let name = if app.deleting {
            format!("{} (deleting)", app.name)
        } else {
            app.name.clone()
        };
        for node in &app.nodes {
            rows.push([
                name.clone(),
                app.hosts.join(","),
                node.name.clone(),
                node.pid.to_string(),
                node.public_port.to_string(),
                node.internal_port
                    .map_or_else(|| "-".to_string(), |port| port.to_string()),
                if node.running { "yes" } else { "no" }.to_string(),
            ]);
        }
    }
    let widths: Vec<usize> = (0..rows[0].len())
        .map(|column| rows.iter().map(|row| row[column].len()).max().unwrap_or(0))
        .collect();
    let table: String = rows
        .iter()
        .map(|row| {
            let cells: Vec<String> = row
                .iter()
                .zip(&widths)
                .map(|(cell, width)| format!("{cell:<width$}"))
                .collect();
            format!("{}\n", cells.join("  ").trim_end())
        })
        .collect();
    let errors: String = status
        .apps
        .iter()
        .flat_map(|app| {
            app.nodes.iter().filter_map(move |node| {
                let error = node.error.as_ref()?;
                Some(format!("{}/{}: {error}\n", app.name, node.name))
            })
        })
        .collect();
    if errors.is_empty() {
        table
    } else {
        format!("{table}\n{errors}")
    }
}
