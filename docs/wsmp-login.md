# Use your own wsmp instance

Connect Cockpit Code to a ws-model-proxy (wsmp) instance without copying an API
key. In the TUI, run:

```text
/login wsmp models.example.com
```

Or use the CLI:

```sh
cockpit-code login wsmp models.example.com
cockpit-code login wsmp models.example.com --device
```

The instance must support Cockpit Code's model API login. Login discovers its
endpoints, asks you to confirm the exact origin, then lets you approve the
models, pools and expiry in wsmp. It creates a provider with the models your
credential can call. Pick one with `/model`, or use
`cockpit-code --model wsmp/<model>`.

The CLI prompts for an instance if omitted in a terminal. For scripts, name it
and pass `--yes` to confirm the origin and allow replacement of an existing
provider. Use `--provider-id work` to choose an ID; otherwise login chooses `wsmp`
or an available host-based ID. Different IDs let you connect several instances.
`--json` prints the provider ID, origin, models, credential store and flow.

## Browser and device flows

On a desktop, login opens a local browser and waits up to five minutes for a
callback on a random port on `127.0.0.1`. The approval URL is also displayed.
The authorization code is protected by PKCE S256 and a random state value;
the listener accepts one callback and then closes.

Over SSH, without a desktop browser, or with `--device`, login shows a URL and a
short code. Open that URL on any device, type the code yourself, and approve the
request. Keep the terminal open while it polls. In the TUI, use
`/login wsmp <host> --device`. An instance administrator can disable device login;
use a browser on the same machine as Cockpit Code in that case. Ctrl+C cancels a
CLI login. In the TUI, Esc declines a confirmation and `/login cancel` stops an
active login or logout. Cancellation lets registered credential work complete or
roll back while the process remains alive; a cancelled token exchange revokes
any returned grant. Normal exit cancels prompts and waits up to six minutes for
in-flight credential work. This bound includes the per-operation lock, HTTP and
store timeouts plus a safety margin. After half a second it shows “finishing the
wsmp login…”. Press Ctrl-C again to quit immediately, abandoning that work:
credential exchange, save, revocation or rollback may remain incomplete. If the
next request says the login ended, run `/login wsmp` again. Revoke any possibly
issued, unused grant in the wsmp dashboard. Crashes can also interrupt this work.

## Check the instance

A host or URL becomes an origin such as `https://models.example.com:8443`.
HTTPS is required, except for `http://localhost`, `http://127.0.0.1` and
`http://[::1]` during local development. Discovery must identify the server as
wsmp, and its endpoints must stay on the same origin. Read the origin confirmation
before approving it. Cockpit Code never follows login redirects to send credentials
to a different origin.

## Credential storage and refresh

Cockpit Code ships for Linux and macOS. Linux uses Secret Service when available,
otherwise a private file. macOS uses the file store until a signing identity
is available. Managed wsmp login is unavailable on Windows. The file is
`<DATA>/credentials/<provider-id>.json`: directory mode 0700 and file mode 0600.
Files are replaced atomically. File credential saves synchronize the directory
before their tokens can be used: unsupported directory fsync is accepted, while
real I/O errors fail the save. Provider-file directory fsync is best effort.
`cockpit-code doctor` prints the resolved config and data paths, the credential
store and whether a credential is present.

`COCKPIT_CODE_CREDENTIAL_STORE=file|keychain` overrides the store selection.
Forcing `keychain` on a system other than Linux fails before authorization.
On Linux the forced store must be available; use `file` if it cannot be used. Treat a credential file as a secret and keep it out of source control and
shared backups. Provider config files contain only a store reference. The agent's
read and search tools require explicit approval to access login credentials,
including lock files and temporary files in the credential directory. Two modes
never ask: `yolo` allows the access; `unattended` refuses a call that names these
files and has the safety model, which is told that reading them is unsafe, judge
any other.

Access tokens last at most ten minutes. Cockpit Code refreshes them shortly
before expiry, or once after a request receives HTTP 401. Refreshes are locked
per provider and canonical data directory across sessions. Secret Service items
keep account `wsmp:<provider-id>:<origin>` and a `dataDir` attribute with that
canonical directory, plus a `provider` attribute for logout recovery, so separate
homes never share a credential. A non-secret
`<DATA>/credentials/<provider-id>.gen` marker invalidates cached tokens in other
processes after credential changes. Rotated refresh tokens are saved before the
new access token is used. Registered refresh and save work continues if the
model request is cancelled, while the process remains alive. If saving a rotation
fails, it stays in memory and the next token request or shutdown retries the save
before using it. If another process changes the credential generation, the
retained rotation is discarded without revoking it: another session may have
recovered that same rotation. A second HTTP 401 after the one refresh and retry
marks the matching credential logged out; it preserves a newer concurrent login.

A process crash between server rotation and durable save can still leave only
the old refresh token on disk. The server keeps that token valid for retries for
30 seconds. A retry within that window can recover the rotated response; after
the window, reuse detection ends the grant and the user must log in again.
Saving before use and protecting refresh from cancellation narrow this window;
they cannot recover from an arbitrarily long process crash. Model API grants expire after 30 days without use, or at
the expiry chosen at consent. If the grant expires, is revoked, or its credential
is missing, Cockpit Code reports that the provider is logged out and asks you to
run `/login wsmp` again; it does not keep retrying a refused refresh.

## Logout and revocation

```text
/logout wsmp
/logout wsmp work
```

```sh
cockpit-code logout wsmp
cockpit-code logout wsmp --provider-id work --yes
cockpit-code logout wsmp --provider-id work --yes --remove-provider
```

Logout attempts server revocation and local credential removal. The TUI
asks whether to remove the provider file too; the CLI keeps it unless
`--remove-provider` is passed. After successful credential removal, a kept
provider remains visible and requires a new login to make requests.
If revocation is unconfirmed, revoke the grant in wsmp's dashboard.

You can revoke a lost machine's grant from the wsmp dashboard's connected apps.
Dashboard revocation takes effect on the next model request and blocks refresh
immediately.

## Provider configuration

Login writes `CONFIG/providers/<provider-id>.json`, for example:

```json
{
  "type": "openai-chat",
  "baseUrl": "https://models.example.com/v1",
  "auth": {
    "type": "wsmp",
    "origin": "https://models.example.com",
    "store": "file"
  },
  "models": {
    "example-model": {}
  }
}
```

The model list and available capabilities come from the instance. The `auth`
block contains no secret. `baseUrl` must have exactly the same scheme, host and
port as `auth.origin`; a provider with `auth` cannot also set an `Authorization` or `Host`
header or run as a command provider. Leave credential management to login and
logout rather than editing the store reference by hand.

## Security notes

The wsmp grant is restricted to the model API and the pools, models and expiry
you approve. It does not grant dashboard, admin, node or MCP access. Approval
shows the client and its self-reported machine name. Device codes are short-lived
and single-use: only type one for a login you started yourself.

Login and token handling redact tokens from errors and debug output and do not
write them to provider files, transcripts or journals. Agent tool output can contain tokens if the agent
deliberately reads credentials through a path computed at run time that the
approval checks cannot recognize. Browser URLs and device codes are shown during
login so you can complete approval; do not share those prompts while a login is
active.

Credential approval checks cover named paths, common shell expansions, recursive
copies, job input and Secret Service commands. Paths computed at run time without
these names can evade static checks; same-session processes can also read an
unlocked Secret Service collection. These checks are a heuristic, not an OS
isolation boundary.

Requests to permitted HTTP loopback origins connect directly, bypassing proxy
environment variables and disabling redirects for discovery, login, token
operations and authenticated model requests. HTTPS uses the normal HTTP client;
login and authenticated requests still reject redirects.
