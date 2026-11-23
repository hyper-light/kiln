# agy 1.5.14 under t3code's launch and handshake

Measured 2026-11-23 with `agy_probe.py` (this folder) against agy 1.5.14 on adacachy (Linux x86-64, a 273 MB
ELF) and on adas-macbook-pro-2 (macOS arm64, Mach-O). kiln named itself as the client. Raw logs stay on each
machine under `~/.cache/agy-takeover/probe-logs/` (Linux) and `~/.cache/agy-probe/logs/` (macOS).

## What was sent

- Launch as A2-A7: `agy acp --gemini-dir <throwaway profile> --app-data-dir antigravity-acp`, the 18 keys removed,
  `SSH_CONNECTION=127.0.0.1 0 127.0.0.1 0`, `GEMINI_HOME`, `AGY_ACP_FORCE_FILE_STORAGE=1`,
  `AGY_CLI_DISABLE_AUTO_UPDATE=1`, `BROWSER` set to a helper that prints a marker line, `PYTHONUNBUFFERED=1`,
  `ELECTRON_RUN_AS_NODE=1`, a run folder as `TMPDIR`, and `settings.json` `{"auth":{"type":"oauth-personal"}}`.
- `initialize` in A20's hybrid shape for a conversation, `clientInfo {"name":"kiln","title":"kiln","version":"0.2.0"}`.
- `authenticate {"methodId":"oauth-personal"}` at once (A23).
- `session/new {cwd, mcpServers: [], _meta: {"antigravity":{"systemPrompt":{"append":"<kiln_probe/>"}}}}` (A31).
- On the Mac's own signed-in agy (no profile flags, the keyring sign-in): the same handshake, then
  `session/set_config_option` model `gemini-3.8-flash-high`, a prompt, `session/resume` in a new process, a prompt,
  and `session/new` then `session/load` of the first session in a third process.

## What agy did

- It accepted the hybrid `initialize` on both platforms and answered in the v1 shape: `protocolVersion: 1`,
  `agentInfo {"name":"Antigravity ACP Server","version":"1.5.14"}`, `loadSession`, `promptCapabilities
  {image: true, audio: false, embeddedContext: true}`, `sessionCapabilities {resume, close, load, list,
  additionalDirectories}`, `auth.logout`, `_meta.antigravity {tier: true, systemPrompt: {append: true}}`, the same
  again under snake_case keys (`load_session`, `session_capabilities`), no `mcpCapabilities`, and four
  `authMethods`: `oauth-personal`, `oauth-business`, `gemini-api-key`, `agent-platform`.
- Signed out, in the private profile: `authenticate` answered `-32603` "No browser is available here (this is a
  remote (SSH) session, ...)" (A25's sign-in-required message), and `session/new` answered `-32000`
  "Authentication required". The BROWSER helper was never called.
- Signed in: `authenticate` answered `{"_meta":{"antigravity":{"tier":{"name":<plan>,"id":<plan id>,"upgradeUri":""}}}}`.
- `session/new` with the `systemPrompt.append` field succeeded. The `model` option lists base ids
  (`gemini-4-neon`, `gemini-4-carbon`, `gemini-4-argon`, `gemini-4-hydrogen`, three `gemini-pro-orchestrator*`,
  `gemini-3.8-flash`, `claude-opus-5-5`, `claude-sonnet-5-5`, `gpt-oss-120b-medium`), current `gemini-4-neon`.
  Modes: `default`, `accept-edits`, `auto`, `plan`.
- `set_config_option` model `gemini-3.8-flash-high`, an unlisted value, was accepted: the model became
  `gemini-3.8-flash` and `thought_level` became `high` (O3's default works on 1.5.14).
- The prompt ended `end_turn` with `usage`, and the reply was the asked word.
- `session/resume` in a new process kept the session id, and its prompt was answered.
- `session/load` after a `session/new` in a new process returned the old session. Of seven notifications during
  the load, five were for the old session and none carried `_meta.isReplay`.
- The run folder given as `TMPDIR` stayed empty on both platforms, during and after. agy 1.5.14 on Linux and macOS
  unpacks nothing per launch; upstream's reason for A6 (about 1 GB per launch) doesn't hold here.
- The person's `~/.gemini` was untouched by the private-profile runs. The profile held `antigravity-acp/`
  (`brain`, `builtin`, `conversations`, `conversation_summaries.db`, `crashes`, `implicit`, `installation_id`,
  `jetski_state.pbtxt`, `log`, `settings.json`) and `config/` (`config.json`, `mcp_config.json`, `.migrated`,
  `projects`), 840 KB in all.
- `--login` (Linux, signed out) printed three stdout lines: `Open this link in a browser to log in with Google:`,
  an empty line, and the link indented by two spaces. Upstream trims each line before matching
  `https://accounts.google.com/` (DRV:463-471). The link had origin `https://accounts.google.com`, path
  `/o/oauth2/auth`, `redirect_uri` `https://antigravity.google/oauth-callback`, `response_type=code`, one `state`,
  PKCE (`code_challenge`, `code_challenge_method`), `access_type`, `prompt`, `scope` and `client_id`, 704
  characters. Closing stdin ended agy with exit 1.

## Not measured yet

- The token file in a private profile after a Google sign-in (A28): needs one sign-in into a private profile.
- Windows: no agy on jupiter yet.
