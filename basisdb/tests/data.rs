//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Exercise the HTTP boundary and both output modes through the installed command shape.

use std::error::Error;
use std::process::{Command, Output};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

async fn invoke(args: &[&str], status: &str, body: &Value) -> Result<(Output, String)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let mut cli = Command::new(env!("CARGO_BIN_EXE_bdb"));
    cli.args(args)
        .env("BASISDB_API_URL", format!("http://{address}"))
        .env("BASISDB_TOKEN", "fixture-token");
    let child = tokio::task::spawn_blocking(move || cli.output());
    let (mut stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept()).await??;
    let mut lines = BufReader::new(&mut stream).lines();
    let mut request = String::new();
    while let Some(line) = lines.next_line().await? {
        if line.is_empty() {
            break;
        }
        request.push_str(&line);
        request.push('\n');
    }
    let body = body.to_string();
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    Ok((child.await??, request))
}

/// An agent can read a known table with just its own credential and preserve every cell.
#[tokio::test]
async fn scoped_row_reads_preserve_nulls_duplicates_and_large_integers() -> Result<()> {
    let rows =
        json!({"columns":["n","n"],"rows":[["9007199254740993",null],["NULL","\u{1b}[31m"]]});
    let (out, request) =
        invoke(&["rows", "events", "--limit", "2", "-o", "json"], "200 OK", &rows).await?;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(serde_json::from_slice::<Value>(&out.stdout)?, rows);
    assert!(request.starts_with("GET /v1/tables/events/rows?limit=2 HTTP/1.1\n"), "{request}");
    assert!(request.to_ascii_lowercase().contains("authorization: bearer fixture-token"));
    Ok(())
}

/// Headers and cells occupy printable columns even when stored text includes terminal escapes.
#[tokio::test]
async fn table_output_escapes_control_characters() -> Result<()> {
    let rows = json!({"columns":["title\nsecond"],"rows":[["row\u{1b}[2J"],[null]]});
    let (out, _) = invoke(&["rows", "events"], "200 OK", &rows).await?;
    let table = std::str::from_utf8(&out.stdout)?;
    assert!(out.status.success());
    assert!(!table.contains('\u{1b}'));
    for token in ["+--", "| title\\nsecond", "===", "NULL", "\\u{1b}[2J"] {
        assert!(table.contains(token), "{table}");
    }
    Ok(())
}

/// Describing a table returns the exact entry selected from the node's catalog.
#[tokio::test]
async fn describe_selects_the_named_catalog_entry() -> Result<()> {
    let entry =
        json!({"name":"events","kind":"documents","columns":[{"name":"data","data_type":"json"}]});
    let catalog = json!([entry, {"name":"logs","kind":"rows","columns":[]}]);
    let (out, request) = invoke(&["describe", "events", "-o", "json"], "200 OK", &catalog).await?;
    assert!(request.starts_with("GET /v1/tables HTTP/1.1\n"));
    assert!(out.status.success());
    assert_eq!(serde_json::from_slice::<Value>(&out.stdout)?, entry);
    let (missing, _) = invoke(&["describe", "missing"], "200 OK", &catalog).await?;
    assert!(!missing.status.success());
    assert_eq!(missing.stdout, b"");
    assert!(String::from_utf8_lossy(&missing.stderr).contains("unknown table missing"));
    Ok(())
}

/// A refusal remains visible to shell control flow and keeps the machine output empty.
#[tokio::test]
async fn rejected_request_exits_unsuccessfully() -> Result<()> {
    let (out, _) =
        invoke(&["tables", "-o", "json"], "403 Forbidden", &json!({"message":"denied"})).await?;
    assert!(!out.status.success());
    assert_eq!(out.stdout, b"");
    assert!(String::from_utf8_lossy(&out.stderr).contains("403 Forbidden"));
    Ok(())
}

/// Interactive entry points report their missing terminal or executable.
#[test]
fn interactive_commands_report_missing_terminal_or_client() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let browse = Command::new(env!("CARGO_BIN_EXE_bdb")).arg("browse").output()?;
    assert!(!browse.status.success());
    assert!(String::from_utf8_lossy(&browse.stderr).contains("requires a terminal"));
    let shell =
        Command::new(env!("CARGO_BIN_EXE_bdb")).arg("shell").env("PATH", dir.path()).output()?;
    assert!(!shell.status.success());
    assert!(String::from_utf8_lossy(&shell.stderr).contains("install the PostgreSQL client"));
    Ok(())
}
