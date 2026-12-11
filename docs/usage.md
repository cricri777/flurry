# Using flurry

Flurry is a work in progress; it only reads from Snowflake and keeps everything in a local SQLite database.

## Commands

```
flurry [command]
```

| Command | What it does |
|---|---|
| `flurry` | Opens the TUI over the roles of the profile synced last. |
| `flurry sync [-p <profile>]` | Collects users, roles, warehouses and grants from Snowflake, replacing what was stored for that profile; other profiles keep their data. |
| `flurry status [-p <profile>]` | Shows a synced profile and the source, time and freshness of each dataset. |
| `flurry profiles [-f table\|json\|csv]` | Lists the synced profiles with their account, role, sync time and number of datasets that failed to collect or refresh. |
| `flurry delete <profile>... \| --all` | Deletes the local data of the given profiles, or of all of them; fails without deleting anything if a profile was never synced. |
| `flurry connection test [-p <profile>]` | Prints the account fingerprint, user, role and warehouse of a login. |
| `flurry refresh user\|role\|warehouse <name> \| --all [-p <profile>]` | Re-reads one entity (or, with `--all`, every stored entity) and its grants with targeted `SHOW` commands into the profile's data. |
| `flurry access <user> <warehouse> [--privilege <privilege>] [-f table\|json\|csv]` | Explains offline which role path gives the user the privilege (default `USAGE`), or says `NO ACCESS` or `UNKNOWN / INCOMPLETE`; unquoted names are upper-cased like in Snowflake. |
| `flurry roles inherits <role> [--inverse] [-f table\|json\|csv]` | Lists, offline, the roles a role inherits directly or transitively (or, with `--inverse`, the roles that inherit it); warns `UNKNOWN / INCOMPLETE` on stderr when role inheritance was not collected. |
| `flurry users\|roles\|warehouses list [-s <text>] [-f table\|json\|csv]` | Lists entities of a synced profile, offline. |

- Only `sync`, `refresh`, `connection test` and `R` in the TUI contact Snowflake; everything else is local.
- Offline commands (`status`, `access`, `roles inherits`, the `list` commands) read the profile synced last, or the one given with `-p <profile>`; a sync without `-p` is stored as `default`.
- `refresh --all` re-reads the entities already listed one by one; entities no longer visible are skipped, and `sync` is faster and also finds new ones.
- `refresh` stops if the login's account fingerprint differs from the one stored for the profile; run `sync` to replace it.
- Progress goes to stderr and results to stdout; errors exit with status 1.

## TUI keys

- `Tab`/`Shift+Tab` or `1`/`2`/`3` switch between Users, Roles and Warehouses; the right pane shows the selected object's details.
- `j`/`k` or Down/Up move the cursor, or select a detail line when the details have focus; `l`/Right/`Enter` focus the details and `h`/Left/`Esc` go back.
- `gg` jumps to the top and `G` to the bottom, in the list, in the details and in the profile picker. `Ctrl+d`/`Ctrl+u` move half a page down/up and `Ctrl+f`/`Ctrl+b` move a full page down/up, in the list, in the details and in the profile picker; a page is the number of visible rows.
- In the details, `l`/Right/`Enter` on a related user, role or warehouse opens it, and `Ctrl+o` or `Backspace` returns to where you were.
- A role's details have a `▸ lineage` fold: the tree of every role that inherits it, directly or not. `L` opens it and `H` closes it (`Enter`/`l`/Space on the line toggle it too), and a role already listed above is marked `(see above)` instead of repeated.
- A role's details end with all its grants, folded by object type (`▸ TABLE (1180)`); `Enter`/`l`/Space unfolds or folds a type, and unfolded types stay open when you move to another role.
- `y` copies the name of the selected row, or the value of the selected detail line, to the clipboard through the terminal (OSC 52).
- `--theme terminal|latte|frappe|macchiato|mocha` (or `FLURRY_THEME`, or `theme` in the [config file](#flurry-configuration)) picks the colors; `terminal` (default) follows the terminal's palette and the others are [Catppuccin](https://catppuccin.com) flavors in truecolor.
- A user's details list `USAGE` access per warehouse (`ACCESS`, `NO ACCESS`, `UNKNOWN / INCOMPLETE`), like `flurry access`.
- `R` opens a profile picker over the connections of the [Snowflake config](#snowflake-configuration) (`j`/`k` choose, `Enter` syncs, `Esc` or `q` cancels). The sync runs in the background and a window shows a spinner, a step bar (`[█████░░░░░] 2/2 grants`) and the log; `Esc`, `q` or `x` cancels the sync, including a pending login or running query, and the window closes by itself when the sync completes cleanly (after a failure or failed datasets it stays open and `Enter` closes it); `b` hides it so you keep browsing while the status line shows the progress, then `R` reopens it and `x` cancels. A sync finished while hidden reports in the status line; the synced profile is then shown, also from an empty database. The TUI cannot ask for an MFA passcode, so set `passcode` in the connection or reuse the cached login of a previous `flurry sync`.
- `T` opens the timings of the last sync, one line per statement from `sync.log` ([Sync](#sync)), opened on the summary; `j`/`k`, `gg`/`G`, `Ctrl+d`/`Ctrl+u` scroll and `Esc`, `q` or `T` close it.
- `P` opens a picker over the synced profiles and `Enter` shows the chosen one; the list title names the profile shown (`Roles · prod`).
- `/` filters the focused pane (`Esc` clears it): the list by name, or the detail lines, including folded ones, until you leave the details.
- `n`/`N` select the next/previous match of the focused pane, wrapping around.
- `:q` or `q` quits.
- While typing a search or a command, `Ctrl+w` deletes the last word and `Ctrl+u` the whole line.

## Sync

- A sync runs `SHOW USERS`, `SHOW ROLES` and `SHOW WAREHOUSES` (paged) concurrently, then `SHOW GRANTS TO ROLE` for every role and `SHOW GRANTS OF ROLE` for every role assigned to at least one user, 64 at a time; this needs no warehouse and gives current grants. Requests Snowflake throttles (HTTP 429 or 503) are retried for about 15 seconds before the sync fails.
- In the TUI the users, roles and warehouses are shown as soon as they are listed, while the grants are still being collected: until the sync ends, the grants are those of the previous sync of the same account, or are reported as not collected yet.
- Without `MANAGE GRANTS`, `SHOW GRANTS` lists only the objects the active role can see, so the grants may be incomplete.
- Above 4000 roles the grants come from `SNOWFLAKE.ACCOUNT_USAGE` instead: the active role then needs access to it and a warehouse, the queries can take several minutes (flurry polls until Snowflake returns the result) and the data can be up to 120 minutes old; `status` labels it.
- A sync is written in one transaction, so a failed sync keeps the profile's previous data.
- If the active role is denied a grant query, the rest is still saved, `status` shows that dataset as `FAILED` with the error (its data is unknown, not empty) and `sync` exits with status 1; any other error aborts the sync.
- Only `SHOW` and `SELECT` statements are ever sent, and user email addresses are not collected.
- `sync` and `R` append the duration of every statement and local step to `$XDG_DATA_HOME/flurry/sync.log` (default `~/.local/share`), with UTC timestamps and the Snowflake query id; `server` is the wait for Snowflake and `download` the result chunks.

## Local files

| Path | Content |
|---|---|
| `~/.local/share/flurry/flurry.db` | Synced data, one copy per profile (`$XDG_DATA_HOME` is honored); contains account metadata, so keep it private. |
| `~/.cache/flurry/session-*.json` | Reusable session tokens (`$XDG_CACHE_HOME` is honored). |

## Flurry configuration

Flurry's own settings live in `~/.config/flurry/config.toml` (`$XDG_CONFIG_HOME` is honored); the file is optional and command-line flags and environment variables override it.

```toml
theme = "mocha"
```

## Snowflake configuration

Connections follow the [Snowflake CLI format](https://docs.snowflake.com/en/developer-guide/snowflake-cli/connecting/configure-cli).

- The directory is `$SNOWFLAKE_HOME`, else `~/.snowflake` if it exists, else `~/.config/snowflake`.
- `config.toml` holds `[connections.<name>]` sections and an optional `default_connection_name`; `connections.toml` replaces them when present.
- The connection is chosen by `--profile`, then `SNOWFLAKE_DEFAULT_CONNECTION_NAME`, then `default_connection_name`, then a connection named `default`.
- `SNOWFLAKE_CONNECTIONS_<NAME>_<KEY>` overrides any key; `SNOWFLAKE_ACCOUNT`, `_USER`, `_ROLE`, `_WAREHOUSE` and `_PRIVATE_KEY_FILE` fill missing ones.
- Keys read: `account`, `user`, `authenticator`, `role`, `warehouse`, `database`, `schema`, `password`, `passcode`, `private_key_file` (or `private_key_path`).

## Authentication

| `authenticator` | Needs | Notes |
|---|---|---|
| `username_password_mfa` | `password`, a TOTP code | Prompts for the code unless `passcode` is set; no Duo push or passkeys. |
| `externalbrowser` | An account with SAML SSO | Opens the browser and catches the redirect on localhost. |
| anything else or unset | `private_key_file` | Key-pair login; not yet tested against a real account. |

- Password and browser logins cache the session token until Snowflake expires it (about an hour); delete `~/.cache/flurry` to force a new login.
- Plain password login without MFA is not supported.

## Not supported yet

- Change summaries and sensitive-data warnings on exports.
- Search inside the TUI.
