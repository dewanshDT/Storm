//! `storm-runtime` — a Storm Runtime Host, the execution plane of the Agent
//! Runtime (decision 77; the vault's *Agent Runtime/V1
//! Specification Freeze* is the spec).
//!
//! The Storm Server is the control plane. It owns identity, ownership,
//! authorization and the session records. A Runtime Host only runs agents:
//! it never learns who owns a session and holds no user data. If a change would
//! have this crate know what a Storm *user* is, the change is wrong.
//!
//! ## What is here (slice 1)
//!
//! - [`provider`]: the provider contract. A provider has a *kind* (how a session
//!   starts) and offers *interactions* (how a human talks to it). The runtime,
//!   not the provider, owns the carrier of an interaction. For a terminal that
//!   carrier is a PTY, and **no PTY type appears in the contract** (freeze
//!   §9.1, AM20).
//! - [`status`]: the one session status vocabulary (freeze §7.2).
//! - [`scrollback`]: the offset-addressed terminal output ring (freeze §11.2,
//!   §11.5).
//! - [`fake`]: a provider with an in-memory terminal and no PTY. It proves the
//!   contract is not the PTY, and it lets every later layer be tested without
//!   an agent binary (AC-A1).
//!
//! ## Slice 2
//!
//! - [`cli`]: the `cli` providers (`claude-code`, `opencode`, `shell`) and
//!   how their sessions end: the whole process group, never just the agent.
//! - `pty`: the carrier the runtime builds around a `cli` launch description.
//!
//! ## Slice 3
//!
//! - [`identity`]: the host key, `host.json`, and the wire formats pinned by
//!   `docs/runtime-vectors.json`.
//! - [`client`]: enrollment and key authentication against the server, which
//!   is verified against its pinned key before anything is sent.
//!
//! ## Slice 4 (decision 77c)
//!
//! - [`config`]: `runtime.toml`, provider env files, and workspace resolution.
//! - [`host`]: `storm-runtime serve`. It runs the link, one uploader per
//!   session, and the `sessions.json` restart table.
//!
//! ## The MCP Gateway (decision 81f)
//!
//! - [`mcp`]: the per-provider config writers, session handles and the
//!   daemon socket's line format. The host forwards; it never authorizes.
//! - [`bridge`]: `storm-runtime mcp-bridge`, the agent's stdio MCP server.
//!
//! ## mcp-connect (decision 105)
//!
//! - [`transport`]: one HTTP exchange with the server over a verified path.
//! - [`race`]: which path (the address or a relay) reaches the server.
//! - [`connection`]: SRP §8's Connection — single-flight races, what may
//!   reset a transport, backoff and status (decision 116i).
//! - [`mcp_connect`]: `storm-runtime mcp-connect`, an external MCP client's
//!   stdio server for the server's own `/mcp`.
//!
//! ## macOS (D14, decision 83)
//!
//! - [`platform`]: everything that differs between Linux and macOS — paths,
//!   the service account and service manager, the default `PATH`, and a PTY
//!   write's wait for room. Nothing else matches on `target_os`.

pub mod agents;
pub mod bridge;
pub mod cli;
pub mod client;
pub mod codex;
pub mod colour_answer;
pub mod command_code;
pub mod config;
pub mod connection;
pub mod credential;
pub mod credential_paths;
pub mod cursor;
pub mod diag;
pub mod fake;
pub mod fsutil;
pub mod harness;
pub mod host;
pub mod http_broker;
pub mod identity;
pub mod install;
pub mod isolation;
pub mod isolation_probe;
pub mod login_env;
pub mod mcp;
pub mod mcp_connect;
pub mod output_redact;
pub mod peer_identity;
pub mod platform;
pub mod plugins;
pub mod profile;
pub mod program_status;
pub mod provider;
mod pty;
pub mod race;
pub mod scrollback;
pub mod secret;
pub mod serve;
pub mod signin;
pub mod srp;
#[cfg(unix)]
pub mod ssh_agent;
pub mod status;
pub mod terminal;
pub mod transport;
pub mod typed;
