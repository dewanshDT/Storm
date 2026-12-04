---
title: Credentials
description: Store keys, tokens and secrets once, and let agents use them without receiving them.
---

A **credential** is a key, token or secret you store once, in the app, for
your agents to use. The idea is *use, don't hold*: an agent uses a credential
to do a job and does not receive its value. Storm keeps the value on your
server, encrypted. The one exception is the **secret** kind, described below,
which reaches the host that runs the command.

Credentials are different from [integrations](/docs/agents/integrations/).
An integration is an MCP server Storm connects to for agents; a credential is
something an agent uses from the command line. Only the server's owner
manages them.

## Adding one

In **Settings › Credentials**, choose **Add**, name it (capital letters,
digits and underscores, such as `CF_TOKEN`), pick a kind and a scope, and
paste the value. The value goes to the server once and never comes back to
the app; you see a fingerprint to tell values apart. Replacing a value keeps
the name, scope and sets.

## The three kinds

| Kind | You store | An agent uses it by | Does the agent see the value? |
|---|---|---|---|
| **SSH key** | An OpenSSH private key and the hosts it may sign in to | Running `ssh`, `scp` or `git` as usual | No |
| **HTTP API** | A token, or a username and password, and the base URLs it is for | Sending requests to `$STORM_CRED_<NAME>` | No |
| **Secret** | Any string up to 32 KiB | `storm-runtime secret run`, `place` or `generate` | **Yes** |

### SSH keys

Paste an ed25519, ECDSA or RSA (2048 bits or more) private key. A passphrase
is used once, to unlock it on import; Storm then stores the key without one,
encrypted. Storm shows the public key, so you can add it to a server.

Add the host keys the credential may sign in to as **allowed hosts**, in
`known_hosts` format, at least one. In a session, `SSH_AUTH_SOCK` points at a
private ssh agent that Storm runs for that session. Use `ssh`, `scp` and `git`
as usual. The key never leaves your server: the agent asks the server to sign,
and the server signs only for a host in the allowed list, only for a live
session in scope. Your own ssh agent keeps working beside it.

Agent forwarding (`ssh -A`) does not carry Storm's keys.

### HTTP APIs

Give the credential one or more **base URLs** (`https://`, or `http://` on
your local network), and how Storm attaches it: a bearer token, basic auth,
a header or a query parameter. You can limit the methods and path prefixes.

Each session with an in-scope HTTP credential gets an environment variable,
`$STORM_CRED_<NAME>`, holding a local address. Send requests to it instead of
to the API:

```sh
curl "$STORM_CRED_CF_TOKEN/client/v4/zones"
```

Storm adds the credential on the server and calls the API at the credential's
first base URL, without following redirects. What the API sends back reaches
the agent, so a response that contains a token is as good as the credential
itself. Storm hides the credential's own value if it appears in a response.
Hosts that run sessions in isolation don't offer HTTP credentials.

### Secrets

A secret is an opaque string, for things that have to be in a program's
environment or input: a deploy password, a signing key.

**An agent can read a secret's value.** `secret run` puts it in the
environment of a command on the host, so the command and anything it runs can
read it. The app marks these **Agents can read this**.

```sh
storm-runtime secret run API_KEY DB_PASSWORD -- ./deploy.sh
storm-runtime secret run --set staging -- ./deploy.sh
storm-runtime secret place TOKEN --pipe -- some-tool login --stdin
storm-runtime secret place TOKEN --ssh deploy@app.example.com:/srv/app/.env --as APP_TOKEN
storm-runtime secret generate DB_PASSWORD --length 32
```

- `run` passes secrets as environment variables of their own names.
- `place --pipe` passes one on the command's standard input.
- `place --ssh` has your server write `VAR=value` into a file on another
  machine, over an in-scope ssh credential, with the system OpenSSH. The value
  never reaches the host that asked. It checks the host key, backs up the
  file and reads the write back.
- `generate` makes a random secret that only `run` and `place` can use. It is
  scoped to the session's workspace, shows only its name and fingerprint, and
  is tagged **Made by an agent**. A session and the sessions it starts can
  make 20.

## Scope

A scope says where a credential may be used:

- **Everywhere** — every session on every host.
- **Hosts** — sessions on the hosts you choose.
- **Workspaces** — sessions whose working directory is inside one of the
  absolute paths you list.

A workspace scope relies on Storm knowing which session is calling, so it is
refused on a host whose [session identity](/docs/agents/hosts/) is not
verified, unless the host runs sessions in isolation. Scope it to the host
instead. You can also label a credential `dev` or `staging`. `prod` is not
available yet.

## Sets

A **set** is a named group of secrets, so an agent can ask for them together:
`storm-runtime secret run --set staging -- ./deploy.sh`. Sets hold secrets
only. A set is all or nothing: if any member is out of scope for the session,
none is passed. A set with no members is deleted, and deleting a credential
removes it from its sets.

## Substitution

An HTTP credential can allow `{{cred:NAME}}` in a request. With **Allow
{{cred:NAME}} in request bodies** on, Storm replaces that text in a header
or body with the credential's value, but only in a request to that
credential's own base URLs, and within its method and path rules. It is
off by default.

This has a cost. An agent can then put the value into a request, and a
service that echoes what it receives would show it back. Turn it on only for
services where that is safe.

## What agents can ask

An agent can call the `list_credentials` tool. It lists the credentials and
sets in scope for its session: name, kind, description, environment and how
to use each. It never returns a value or a fingerprint.

## What Storm records

The server records an event in its security events whenever a credential is
set, replaced, changed or removed, used, placed or generated, or when a use is
refused. Each names the credential, kind, fingerprint and, where it applies,
the session, host and destination. Never a value. The app has no page for
these events yet.

## Limits

- **Prod credentials are not available yet.**
- **Logins that a tool owns** (`gh`, `wrangler` and the like) are out of
  scope. Storm doesn't manage a login another tool keeps for itself.
- **There is no `ssh -A`.** Storm's keys are not forwarded to other machines.
- **Redaction is best-effort.** For the secrets a host delivered to a
  command, Storm hides the raw text, its base64 and its URL-encoded form from
  the session's terminal output; the server does the same for HTTP values in
  responses. It skips
  values shorter than 8 bytes, and doesn't catch MIME-wrapped base64, a value
  split by a full-screen program's cursor movement, or other changes to it.
- **A secret is readable.** Use an SSH or HTTP credential where you can.
