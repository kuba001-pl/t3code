# T3 Code (Rust)

The Rust port of T3 Code: a Rust server plus a native desktop client built on
[GPUI](https://gpui.rs), replacing Electron. It lives in its own Cargo workspace
so the standalone crates under `native/` stay independent.

## Layout

| Crate                | Kind      | Purpose                                            |
| -------------------- | --------- | -------------------------------------------------- |
| `crates/t3-protocol` | lib       | Wire types: Effect RPC framing and core schemas    |
| `crates/t3-client`   | lib       | WebSocket RPC client for any T3 server             |
| `crates/t3-server`   | lib + bin | The server; binary `t3`                            |
| `crates/t3-desktop`  | bin       | GPUI desktop client; colors live in `src/theme.rs` |
| `crates/t3-devices`  | lib + bin | Simulator/emulator driver; binary `t3-device`      |

## Run

```sh
cd rust
cargo run -p t3-desktop          # native window (Wayland or X11)
# serve a T3 home (never ~/.t3 while the real app runs: the home's lock admits one server,
# Node or Rust); `t3 pair --base-dir <home>` mints a pairing link for a running server
cargo run -p t3-server --bin t3 -- serve --base-dir <home> --port 3774
# point the web dev client at it: in apps/web, T3CODE_PORT=3774 T3CODE_SINGLE_ORIGIN_DEV=1 vp dev
# a bearer token for the server's /mcp endpoint (agent tools such as device_open)
cargo run -p t3-server --bin t3 -- mcp-token --base-dir <home>
# pair with a running T3 server, list threads, follow or start one
cargo run -p t3-client --example t3-probe -- --url http://127.0.0.1:3773 \
  --pair '<pairing link>' --token-file /tmp/t3-token
```

The server runs ACP agents configured in the home's `settings.json` as `acpRegistry`
instances with `source: "local"`. For a free agent, point `devReplay` at the dev-only
replay agent: `commandPath` = `rust/target/debug/t3-dev-replay`, `commandArgs` =
`["<checkout>/apps/server/scripts"]` (where its recorded transcripts live).

Grok Build (the `cursor` driver) runs through the Cursor Agent SDK, which only exists for
Node: the server starts T3 Code's own SDK worker as `node <entry> __cursor-sdk-worker`, with
`<entry>` from `T3CODE_CURSOR_WORKER_ENTRY` (T3 Code's Node server `bin.mjs`, or
`apps/server/src/bin.ts` in a checkout) and `node` from `T3CODE_CURSOR_NODE`.

Linux needs the usual GPUI system libraries: xkbcommon, wayland, xcb, vulkan,
fontconfig, freetype.

The desktop app pairs on first launch (paste a pairing link) and keeps the credential in
`$XDG_CONFIG_HOME/t3code-desktop/server.json` (mode 0600); `T3_DESKTOP_CONFIG_DIR` points it
elsewhere, `T3_DESKTOP_THEME=dark|light` overrides the system appearance. Debug builds also
read commands from the file or FIFO named by `T3_DESKTOP_AUTOMATION`, one per line (`pair`,
`select`, `new-thread`, `model`, `type`, `send`, `approve`, `choose`, `interrupt`,
`right-panel`, `device-surface`, `device-open <id>`, `device-tap <x> <y>`, ...; see
`crates/t3-desktop/src/automation.rs`), so flows can be driven where input cannot be injected.

## Check

```sh
rust/scripts/check.sh   # fmt --check, clippy -D warnings, tests
```

## GPUI choice

We depend on **`gpui-kit = "=0.13.0"`** (longbridge), which re-exports GPUI as
`gpui_kit::*` and pins its own GPUI snapshot (`gpui-pre =0.3.16`, Zed at
`344bcda`). It also includes `gpui-component`: text inputs, virtual lists,
scroll areas, markdown, and a code editor. We would otherwise build all of
those ourselves, and the T3 Code composer and timeline need them.

Alternatives we considered:

- **crates.io `gpui` 0.3.0** (the official standalone release from
  `zed-industries/gpui`) works, but it has no component layer, and its types
  are a different crate from the `gpui-pre` that gpui-kit 0.13 uses, so the two
  cannot be mixed. gpui-kit's `main` branch is moving to the standalone release,
  so we can switch once a gpui-kit version ships on it.
- **git dependency on `zed-industries/zed`** pulls the whole Zed workspace and
  gives no semver. Not worth it now that published crates exist.

Keep the pin exact. gpui-kit releases weekly and makes breaking changes, so
upgrade on purpose.

## Toolchain

`rust-toolchain.toml` pins **1.100.0**. That is the version GPUI itself pins,
and older compilers fail because GPUI uses `str::trim_prefix`.

## The bundled Node runtime

Two features need Node: the Cursor provider (`@cursor/sdk`, a proprietary Node library) and
Workflows (definitions are TypeScript that may import Node built-ins, run by T3's own Effect
engine). Both run T3's own source as a worker process that speaks NDJSON on stdio. The server
starts one only when a Cursor session opens, or when workflows are on and there is a definition or
an earlier run.

- `node rust/node-worker/build.mjs --src <T3 checkout with dependencies installed>` bundles the
  workers into `rust/target/node-worker` (git-ignored). `--without-cursor` leaves the Cursor SDK
  out; read its licence before shipping a build that contains it.
- `t3 __bundle-node <out> --node <node binary>` appends the workers and Node to the executable
  (`--exe` for another one). They unpack once into `$XDG_CACHE_HOME/t3code/node-runtime`.
- Debug builds use `rust/target/node-worker` and `node` on `PATH`. `T3CODE_NODE_WORKER_DIR` and
  `T3CODE_NODE` override either.
- Rebuild the workers whenever the T3 source they come from changes: the workflow engine and the
  database schema of the server must be from the same version.
