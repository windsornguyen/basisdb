//===----------------------------------------------------------------------===//
// Copyright (c) 2026 Dedalus Labs, Inc. and its contributors
// SPDX-License-Identifier: MIT
//===----------------------------------------------------------------------===//

//! Bearer tokens for the client API and the SQL listener.
//!
//! A node stores only the SHA-256 of each token. The admin token grants
//! `AdminService`, the client token grants everything else, and neither
//! grants the other's routes. A table reader grants one table's row read.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use axum::extract::{Path, Request, State};
use axum::http::header::{AUTHORIZATION, WWW_AUTHENTICATE};
use axum::http::{HeaderMap, HeaderValue};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use basisdb_sql::serve::{Login, Password};
use connectrpc::ConnectError;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use thiserror::Error;

use crate::auth::{decode_hex, encode_hex};

const TOKEN_BYTES: usize = 32;
const DIGEST_BYTES: usize = 32;
const ADMIN_ROUTES: &str = "/basisdb.admin.v1.AdminService/";
const CONNECT_ROUTES: &str = "/basisdb.";
const BEARER: &str = "bearer ";

/// The SHA-256 of a bearer token, which is all a node keeps of it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TokenDigest([u8; DIGEST_BYTES]);

/// A configured token digest is not exactly 32 hexadecimal bytes.
#[derive(Debug, Error)]
#[error("token digest must be exactly 64 hexadecimal characters")]
pub struct InvalidTokenDigest;

impl TokenDigest {
    /// Parse a 64-character hexadecimal digest.
    pub fn from_hex(value: &str) -> Result<Self, InvalidTokenDigest> {
        decode_hex(value).map(Self).ok_or(InvalidTokenDigest)
    }

    /// The digest of `token`.
    #[must_use]
    pub fn of(token: &[u8]) -> Self {
        let mut digest = [0; DIGEST_BYTES];
        digest.copy_from_slice(&Sha256::digest(token));
        Self(digest)
    }

    fn matches(&self, token: &[u8]) -> bool {
        Self::of(token).0.ct_eq(&self.0).into()
    }
}

impl fmt::Display for TokenDigest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&encode_hex(&self.0))
    }
}

impl fmt::Debug for TokenDigest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "TokenDigest({self})")
    }
}

impl Password for TokenDigest {
    fn verify(&self, presented: &[u8]) -> bool {
        self.matches(presented)
    }
}

/// A fresh random token, as hexadecimal, and the digest a config stores for it.
pub fn new_token() -> Result<(String, TokenDigest), getrandom::Error> {
    let mut bytes = [0; TOKEN_BYTES];
    getrandom::fill(&mut bytes)?;
    let token = encode_hex(&bytes);
    let digest = TokenDigest::of(token.as_bytes());
    Ok((token, digest))
}

/// Who may call the client API and the SQL listener.
#[derive(Debug, Clone)]
pub enum ClientAuth {
    /// Every caller is trusted, which the config allows only on loopback addresses.
    Open,
    /// Callers present a bearer token whose digest matches their route's.
    Token {
        /// Grants the KV, table and SQL routes.
        client: TokenDigest,
        /// Grants `AdminService`, including `Rejoin`.
        admin: TokenDigest,
        /// Each digest grants the row-read endpoint for its table.
        readers: BTreeMap<String, TokenDigest>,
    },
}

#[derive(Clone, Copy)]
enum Grant<'a> {
    Client,
    Admin,
    ReadRows(&'a str),
}

impl ClientAuth {
    fn check(&self, grant: Grant<'_>, headers: &HeaderMap) -> Result<(), Denied> {
        let Self::Token { client, admin, readers } = self else {
            return Ok(());
        };
        let token = bearer(headers).ok_or(Denied::Missing)?;
        let granted = match grant {
            Grant::Admin => admin.matches(token),
            Grant::Client => client.matches(token),
            Grant::ReadRows(name) => {
                client.matches(token)
                    || readers.get(name).is_some_and(|digest| digest.matches(token))
            }
        };
        if granted { Ok(()) } else { Err(Denied::Wrong) }
    }

    /// How a SQL connection proves itself: the client token as its password.
    pub(crate) fn sql_login(&self) -> Login {
        match self {
            Self::Open => Login::Trust,
            Self::Token { client, .. } => Login::Password(Arc::new(*client)),
        }
    }
}

/// The token after `Bearer `, whose scheme is case-insensitive (RFC 9110 §11.1).
fn bearer(headers: &HeaderMap) -> Option<&[u8]> {
    let value = headers.get(AUTHORIZATION)?.as_bytes();
    let scheme = value.get(..BEARER.len())?;
    scheme.eq_ignore_ascii_case(BEARER.as_bytes()).then(|| &value[BEARER.len()..])
}

#[derive(Debug, Clone, Copy)]
enum Denied {
    Missing,
    Wrong,
}

impl Denied {
    fn into_response(self, connect: bool) -> Response {
        let error = match self {
            Self::Missing => ConnectError::unauthenticated("A bearer token is required."),
            Self::Wrong => {
                ConnectError::permission_denied("The bearer token does not grant this route.")
            }
        };
        let mut response = if connect {
            error.into_response()
        } else {
            (error.http_status(), error.message.unwrap_or_default()).into_response()
        };
        if let Self::Missing = self {
            response.headers_mut().insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

/// Refuse a client API request whose bearer token does not grant its route.
pub(crate) async fn require_token(
    State(auth): State<Arc<ClientAuth>>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    let grant = if path.starts_with(ADMIN_ROUTES) { Grant::Admin } else { Grant::Client };
    let connect = path.starts_with(CONNECT_ROUTES);
    match auth.check(grant, request.headers()) {
        Ok(()) => next.run(request).await,
        Err(denied) => denied.into_response(connect),
    }
}

/// The router supplies the same decoded table name to authorization and execution.
pub(crate) async fn require_table_reader(
    State(auth): State<Arc<ClientAuth>>,
    Path(name): Path<String>,
    request: Request,
    next: Next,
) -> Response {
    match auth.check(Grant::ReadRows(&name), request.headers()) {
        Ok(()) => next.run(request).await,
        Err(denied) => denied.into_response(false),
    }
}

/// The admin token a rollback-mode node presents when it calls `Rejoin` on a peer.
#[derive(Clone)]
pub struct AdminToken {
    header: HeaderValue,
    digest: TokenDigest,
}

/// A configured admin token cannot be sent as an HTTP header.
#[derive(Debug, Error)]
#[error("auth.admin_token must be printable ASCII")]
pub struct InvalidAdminToken;

impl AdminToken {
    /// Wrap a plaintext token for use as a bearer credential.
    pub fn new(token: &str) -> Result<Self, InvalidAdminToken> {
        let mut header =
            HeaderValue::try_from(format!("Bearer {token}")).map_err(|_| InvalidAdminToken)?;
        header.set_sensitive(true);
        Ok(Self { header, digest: TokenDigest::of(token.as_bytes()) })
    }

    /// The digest a node's `admin_token_sha256` holds for this token.
    #[must_use]
    pub fn digest(&self) -> TokenDigest {
        self.digest
    }

    pub(crate) fn header(&self) -> HeaderValue {
        self.header.clone()
    }
}

impl fmt::Debug for AdminToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AdminToken([REDACTED])")
    }
}
