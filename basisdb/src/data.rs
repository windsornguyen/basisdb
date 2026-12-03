//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Human and machine views of the node's read API.

use std::env;
use std::io::{self, IsTerminal, Write};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::Duration;

use basisdb_sql::catalog::{self, CatalogTable, DEFAULT_ROW_LIMIT, TableRows};
use clap::{Args, ValueEnum};
use comfy_table::{ContentArrangement, Table, presets::ASCII_FULL_CONDENSED};
use inquire::Select;
use miette::{Context, IntoDiagnostic, Result, bail, miette};
use reqwest::{Client, Url, header, redirect};
use serde::Serialize;
use serde::de::DeserializeOwned;

#[derive(Debug, Args)]
pub(super) struct Endpoint {
    /// HTTP URL of the BasisDB leader.
    #[arg(
        long,
        env = "BASISDB_API_URL",
        hide_env_values = true,
        default_value = "http://127.0.0.1:19090"
    )]
    api_url: Url,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Output {
    Table,
    Json,
}

#[derive(Debug, Args)]
pub(super) struct ReadOptions {
    #[command(flatten)]
    endpoint: Endpoint,
    /// Render an ASCII table or print the API value as JSON.
    #[arg(short, long, value_enum, default_value_t = Output::Table)]
    output: Output,
}

struct Api {
    base: Url,
    http: Client,
}

impl Api {
    fn connect(endpoint: &Endpoint) -> Result<Self> {
        let base = &endpoint.api_url;
        if !matches!(base.scheme(), "https" | "http")
            || base.host().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            bail!("--api-url requires an HTTP or HTTPS URL without credentials, query or fragment");
        }
        let mut headers = header::HeaderMap::new();
        if let Some(token) = env::var_os("BASISDB_TOKEN") {
            let token = token.to_str().ok_or_else(|| miette!("BASISDB_TOKEN must be UTF-8"))?;
            let mut value = header::HeaderValue::from_str(&format!("Bearer {token}"))
                .into_diagnostic()
                .context("invalid BASISDB_TOKEN")?;
            value.set_sensitive(true);
            headers.insert(header::AUTHORIZATION, value);
        }
        let http = Client::builder()
            .default_headers(headers)
            .redirect(redirect::Policy::none())
            .timeout(Duration::from_secs(30))
            .build()
            .into_diagnostic()?;
        Ok(Self { base: base.clone(), http })
    }

    fn url(&self, segments: &[&str]) -> Result<Url> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|()| miette!("--api-url must identify a server"))?
            .pop_if_empty()
            .extend(segments.iter());
        Ok(url)
    }

    async fn get<T: DeserializeOwned>(&self, url: Url) -> Result<T> {
        let response = self.http.get(url).send().await.into_diagnostic()?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.into_diagnostic()?;
            bail!("BasisDB returned HTTP {status}: {}", printable(body.trim()));
        }
        response.json().await.into_diagnostic().context("reading BasisDB response")
    }

    async fn tables(&self) -> Result<Vec<CatalogTable>> {
        self.get(self.url(&["v1", "tables"])?).await
    }

    async fn rows(&self, name: &str, limit: u32) -> Result<TableRows> {
        if !catalog::valid_name(name) {
            bail!("invalid table name {}", printable(name));
        }
        let mut url = self.url(&["v1", "tables", name, "rows"])?;
        url.query_pairs_mut().append_pair("limit", &limit.to_string());
        self.get(url).await
    }
}

impl ReadOptions {
    pub(super) async fn tables(&self) -> Result<()> {
        let tables = Api::connect(&self.endpoint)?.tables().await?;
        self.output.write(&tables, || {
            let mut out = table(["Name", "Kind"]);
            for entry in &tables {
                out.add_row([printable(&entry.name), entry.kind.as_str().to_owned()]);
            }
            out
        })
    }

    pub(super) async fn describe(&self, name: &str) -> Result<()> {
        let tables = Api::connect(&self.endpoint)?.tables().await?;
        let entry = tables
            .iter()
            .find(|entry| entry.name == name)
            .ok_or_else(|| miette!("unknown table {}", printable(name)))?;
        self.output.write(entry, || columns(entry))
    }

    pub(super) async fn rows(&self, name: &str, limit: u32) -> Result<()> {
        let rows = Api::connect(&self.endpoint)?.rows(name, limit).await?;
        self.output.write(&rows, || values(&rows))
    }
}

impl Output {
    fn write(self, value: &impl Serialize, render: impl FnOnce() -> Table) -> Result<()> {
        let mut out = io::stdout().lock();
        match self {
            Self::Json => {
                serde_json::to_writer(&mut out, value).into_diagnostic()?;
                writeln!(out).into_diagnostic()
            }
            Self::Table => writeln!(out, "{}", render()).into_diagnostic(),
        }
    }
}

fn table(headers: impl IntoIterator<Item = impl AsRef<str>>) -> Table {
    let mut table = Table::new();
    table
        .load_style(ASCII_FULL_CONDENSED)
        .set_content_arrangement(ContentArrangement::Dynamic)
        .set_header(headers.into_iter().map(|name| printable(name.as_ref())));
    table
}

fn columns(entry: &CatalogTable) -> Table {
    let mut out = table(["Column", "Type"]);
    for column in &entry.columns {
        out.add_row([printable(&column.name), printable(&column.data_type)]);
    }
    out
}

fn values(rows: &TableRows) -> Table {
    let mut out = table(&rows.columns);
    for row in &rows.rows {
        out.add_row(row.iter().map(|value| printable(value.as_deref().unwrap_or("NULL"))));
    }
    out
}

/// A database value can contain terminal control sequences.
fn printable(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() {
            out.extend(ch.escape_debug());
        } else {
            out.push(ch);
        }
    }
    out
}

pub(super) async fn browse(endpoint: Endpoint) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() || !io::stderr().is_terminal() {
        bail!("bdb browse requires a terminal; use bdb tables -o json in a pipe");
    }
    let api = Api::connect(&endpoint)?;
    let entries = api.tables().await?;
    if entries.is_empty() {
        writeln!(io::stdout().lock(), "No tables.").into_diagnostic()?;
        return Ok(());
    }
    let names: Vec<_> = entries.iter().map(|entry| printable(&entry.name)).collect();
    let mut selected = 0;
    while let Some(choice) = Select::new("Table", names.iter().collect())
        .with_help_message("Type to find a table. Enter to inspect. Esc to quit.")
        .with_starting_cursor(selected)
        .raw_prompt_skippable()
        .into_diagnostic()?
    {
        selected = choice.index;
        let entry = &entries[selected];
        writeln!(io::stdout().lock(), "{}", columns(entry)).into_diagnostic()?;
        let action = Select::new("Action", vec!["Preview rows", "Tables"])
            .with_help_message("Enter to select. Esc for tables.")
            .without_filtering()
            .prompt_skippable()
            .into_diagnostic()?;
        if action == Some("Preview rows") {
            let rows = api.rows(&entry.name, DEFAULT_ROW_LIMIT).await?;
            Output::Table.write(&rows, || values(&rows))?;
        }
    }
    Ok(())
}

pub(super) fn shell(host: &str, port: u16) -> Result<()> {
    let mut command = Command::new("psql");
    command.args([
        "-X",
        "-w",
        "--host",
        host,
        "--port",
        &port.to_string(),
        "--username",
        "basisdb",
        "--dbname",
        "basisdb",
        "--pset",
        "border=2",
        "--pset",
        "linestyle=ascii",
        "--pset",
        "null=NULL",
        "--set",
        "ON_ERROR_STOP=on",
    ]);
    command
        .env_remove("PGHOSTADDR")
        .env_remove("PGSERVICE")
        .env_remove("PGPASSWORD")
        .env("PGPASSFILE", "/dev/null");
    if let Some(token) = env::var_os("BASISDB_TOKEN") {
        command.env("PGPASSWORD", token).env_remove("BASISDB_TOKEN");
    }
    Err(command.exec())
        .into_diagnostic()
        .context("starting psql; install the PostgreSQL client to use bdb shell")
}
