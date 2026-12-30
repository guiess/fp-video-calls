# Build and validate M² Calls

These instructions describe a clean-checkout development path for repository
commit `482a83a83db50d75792610fc009f0fb87d24971d` and later compatible revisions.
They do not require production credentials.

## Supported toolchain

- Git
- Node.js 24.22.2 and its bundled npm 11.19.1 for the server
- JDK 17 for Android; JDK 21 or newer for the Firestore emulator
- Android SDK 34 with Android build tools required by AGP 8.2.2
- Bash or PowerShell

The server selects Node 24.x; `server/.nvmrc` pins the qualification patch.
Use an isolated official Node distribution verified against its release
`SHASUMS256.txt`, or `nvm use` from `server`. Do not reuse native dependencies
installed under Node 20, 22, or 26. The producer pin is distinct from the
accepted Azure serving patch, Node 24.22.3 / ABI 137; source metadata alone is
not deployment proof. See the [deployment guide](docs/azure-deploy.md).
Existing web/Firestore Node 22 qualification remains historical evidence.

## Clone

```bash
git clone https://github.com/guiess/fp-video-calls.git
cd fp-video-calls
```

Do not reuse `server-deploy.zip` as source or rollback evidence. It is tracked
historical material and is not the canonical source tree.

## Documentation checks

```bash
node --test scripts/tests/*.test.mjs
node scripts/validate-portfolio.mjs .
node scripts/validate-release-manifest.mjs docs/releases/mobile-v1.0-receipt.json
```

The scripts use only Node built-ins. Validation errors go to stderr and return
exit code `2`; usage errors return `64`; unexpected runtime failures return `1`.

## Firestore location authorization

From `tests/firestore`:

```bash
npm ci
npm test
```

Use Node.js 22.22.2+ within 22.x (or 24.15.0+ within 24.x) and put JDK 21 or
newer's `bin` directory on `PATH` for this command (Android still uses JDK 17).
On PowerShell, if `JAVA_HOME` points to
JDK 21, run `$env:PATH = "$env:JAVA_HOME\bin;$env:PATH"` first.

The isolated test package pins the Firebase CLI, rules test SDK, and client SDK;
the first run downloads the official Firestore emulator. No Firebase login,
service-account key, Android config, or production data is required. The test
command uses `firebase.test.json`, loopback ports 8087/4407/4507, and the
non-live `demo-location-auth` project. It starts/stops the emulator and returns
nonzero on failures. Do not change the test project to a live project.

Coverage includes owner/selected-recipient reads, ordered queries and listeners,
owner-only writes/deletes, malformed/missing private settings, private-document
isolation, recipient removal/re-addition, and retained-data toggle semantics.
These tests validate repository rules, not live permissions. See the
[Firebase deployment guidance](docs/azure-deploy.md#firebase) for explicit
targeting, rules-only deployment, and rollback precautions.

## Web

```bash
cd web
npm ci
npm test
npm run build
```

Start a local development server:

```bash
npm run dev
```

`web/public/config.js` and Vite values are public configuration. Use only
non-secret endpoints/settings.

## Server

```bash
cd server
node --version
npm ci
node node_modules/vitest/vitest.mjs run
npm run test:turn
npm run test:telemetry
```

Before the Sharp upgrade, the baseline server suite had one known mismatch:
the small-WebP test expects JPEG conversion while the current implementation
preserves the original WebP when no resize is needed. The integrated Sharp
tests now assert this preserved behavior correctly.

There is no server transpilation step. A production source build is a clean
Linux Node 24 `npm ci --omit=dev`, including optional native packages and install
scripts, followed by `npm start`. Run tests in a separate development restore;
do not copy Windows `node_modules` or rely on Vitest/socket.io-client being
installed in production. Record actual Node/ABI, SQLite and `sharp.versions`
along with synthetic image and HTTP/Socket.IO readiness results.

### Explicit ready-artifact preparation

The approved ready mode prepares dependencies locally rather than relying on
Azure Oryx SDK acquisition. It does **not** change application/package/lock/pin
bytes or the Azure-managed serving executable. Existing Linux x64 Python 3.10+
standard-library tooling, Git and the checksum-verified Node/npm distributions
are required; no new dependency or tool installation is performed.

```bash
python3 -m unittest discover -s scripts/tests -p 'test_ready*.py'
python3 scripts/produce-ready-server.py --repo <checkout> --commit <full-commit> --profile forward --node <qualified-node24-bin> --output <owned-artifacts>/forward.zip
python3 scripts/validate-ready-server.py --repo <checkout> --commit <full-commit> --profile forward --zip <owned-artifacts>/forward.zip --receipt <owned-artifacts>/forward.zip.receipt.json
```

Use the reviewed original `b8b0c7bc5157f1f6676cc8ce165486d14067102c`,
`--profile rollback` and qualified Node 20.20.2 for the independent recovery
artifact. Forward producer Node is 24.22.2 / ABI 137; rollback is 20.20.2 / ABI 115.
Windows-hosted worktrees can use the existing Windows Git executable via
`--git` from WSL and its Windows checkout path with `--repo`; do not read the
shared main checkout. Artifact preparation requires network access to unchanged
lock URLs, but does not inherit author credentials or registry configuration.

Each invocation creates a new isolated production restore, ZIP, external receipt
and owned local evidence directory. A failed operation does not produce a valid
receipt; never use its partial ZIP. Successful receipts inventory every payload,
mode/hash, actual graph, OS/libc and native execution result. Published production
files and licenses are retained. Only npm-generated contained `.bin` symlinks are
excluded and inventoried; their published targets remain. Other links fail
closed rather than relying on unproven Azure ZIP link behavior. `[CUSTOM]`

For **remote control**, use `--profile rc-forward` on **both** commands above,
with the full final candidate SHA and a new `rc-forward.zip` and matching
`.receipt.json`. Retain Git history including `bb0a6d86effd3aa8a209c84173a8f39cc350b38b`
(the two RC runtime files) and `aa201067df114b2f84d5b99aeee9d02fce4f06ff`
(every other forward file). The former is a candidate pin, not release approval.
Any runtime edit requires a new explicit pin and verification, not an override.
Historical `forward` and `rollback` do not include RC. Never use the repository's
historical `server-deploy.zip` or a desktop development restore as the payload.

The separate validator accepts only explicit `forward`, `rc-forward` and `rollback` profiles.
The existing JavaScript source-only validator still rejects `node_modules`.
Validation measures the full actual ZIP stream through DEFLATE EOS and CRC,
not declared sizes alone; local/central header contradictions are rejected before
extraction. ELF structural checks are separate from required real native execution.
Every package's platform classification and every final native-report field must
agree with the qualified profile. Executed tool digests must match committed bytes
or the explicitly derived CRLF variant, not an arbitrary normalized fingerprint.

For read-only CLI regressions against an existing qualified artifact, set
`M2_READY_TEST_ZIP` and `M2_READY_TEST_RECEIPT`; optionally set
`M2_READY_TEST_REPO`/`M2_READY_TEST_GIT` for a Windows worktree bridge. These tests
mutate only temporary receipts and never restore dependencies or deploy.
Command failures retain bounded redacted stage/exit/code/stdout/stderr JSON at
the actual owned evidence path, including Git, npm-ls and native load failures.
Ready processing caps are 500 MiB compressed, 1 GiB expanded, 20,000 entries and
depth 20; original source-mode limits are unchanged. Producer/validator usage
errors return 2 (argparse); validation/restore failures return 2 with stderr
diagnostics; successful JSON goes to stdout. No script here deploys anything.

Final artifact qualification on the actual worker, bounded temporary-path
cleanup, managed bootstrap ownership, dependency replacement and safe build-flag
restoration remain release prerequisites; local packaging does not establish
them. See [ready deployment](docs/azure-deploy.md#explicit-ready-artifact-mode).

Start without production integrations:

```bash
npm start
```

The process can run with Firebase/Blob/TURN integrations unavailable, but the
affected features will be absent or return explicit configuration failures.
Never insert real secrets into commands, screenshots, logs, or committed files.

## Windows remote control

Use the Rust MSVC toolchain and Visual Studio C++ build tools with a Windows SDK.
From an x64 Native Tools prompt, with Node 24 and the server development restore
above available for the loopback interoperability test:

```cmd
cd remote-control
cargo test --locked -- --include-ignored
cargo build --locked --release
cargo run --locked
```

For local UAT, start the **candidate** server separately (`cd server`, set
`HOST=127.0.0.1`, then `npm start`). In **both** desktop windows replace the
Azure default with `http://127.0.0.1:3000` before sharing or connecting.
Non-loopback servers require a trusted HTTPS origin. No Firebase account is
required; UUID labels do not authenticate identity. Use non-sensitive test data.

1. Share the nine-digit code privately. Compare the eight-character request ID
   over a trusted channel. Deny once and verify no screen or audio starts.
2. Generate a new code. Approve only the expected viewer for screen and system
   audio. Check the host sharing indicator, test input denial and grant, then
   revoke during a drag. Stop with **Esc** in the host window, or hold
   **Ctrl+Alt+F10** on the Windows host even when the app is minimized.
   Reconnects must start fresh. Test a harmless nonempty file up to 4 MiB.
   Only one file awaits approval; additional arrivals are discarded until
   resolved. Save to a new path after the host confirms control is off. An
   oversized local selection should show an error without ending the session.
3. Both peers must be built from this candidate. Older v1.1.0 binaries lack
   protocol-v2 consent and are intentionally incompatible. Check the source SHA,
   not just the Cargo version. `/api/turn` returns `urls`, `username` and
   `credential`. The locked Rust ICE implementation supports only `turn:` over
   UDP, not TURN/TCP or `turns:`. Unsupported-only relay lists report an error.
   STUN-only fallback when credentials are unavailable does **not** verify relay
   reachability. Test the UDP relay separately on an authorized network.

**Network privacy:** after approval, even with a loopback signaling server, both
desktops use Google's external `stun.l.google.com:19302` for ICE discovery.
Google can see source IP, port and request timing. ICE may expose network
addresses to the peer; TURN operators see connection metadata and relay
encrypted traffic. The sharing indicator covers the screen and system audio;
viewer mute affects playback only. The automated two-peer test uses local
synthetic data and no external ICE servers.

## Android

Before running Android Gradle tasks, download the Firebase Android client
configuration for package `com.fpvideocalls` from your Firebase project and save
it as `mobile-kotlin/app/google-services.json`. The file is intentionally ignored
by Git. The Google Services Gradle task requires it for the documented build and
test commands, even when no device will contact Firebase.

Use the Firebase project intended for your build. A separate development project
can be used for isolated testing. Google sign-in also requires the build's
signing certificate to be registered for that Android app in Firebase.
Do not substitute a Firebase Admin service-account file for this client config.

From `mobile-kotlin`:

```bash
bash ./gradlew --version
bash ./gradlew test
bash ./gradlew assembleDebug
```

The wrapper is tracked without an executable bit, so Bash commands above invoke
it through `bash` explicitly. On Windows PowerShell, use `.\gradlew.bat` instead.
JDK 17 is required. The application ID remains
`com.fpvideocalls`, and debug APK outputs retain the technical `M2Calls` prefix.

Unit tests do not need access to production Firebase services, but the client
configuration file is still required by the Gradle setup above.

Android lint is available as a separate local diagnostic:

```bash
bash ./gradlew lint
```

The reviewed source currently reports 3 errors and 58 warnings, recorded in
[docs/validation-status.md](docs/validation-status.md). No lint baseline is
retained in the repository.

## Windows desktop remote control

From `remote-control`, with the existing Rust/MSVC x64 toolchain:

```powershell
cargo test --locked --target x86_64-pc-windows-msvc clipboard
cargo test --locked
cargo build --locked --release
.\target\release\m2-remote-control.exe
```

The last two commands use the installed host target; verify `rustc -vV` reports
`x86_64-pc-windows-msvc`. To cross-target explicitly, use
`cargo build --locked --release --target x86_64-pc-windows-msvc` and the matching
`target\x86_64-pc-windows-msvc\release` output instead.

The Windows SDK resource compiler embeds `remote-control/assets/eclipse.ico`
in the executable. The window and WiX installed-app entry use the same icon;
shortcuts inherit it from the executable. No separate icon file is needed at runtime.

Clipboard tests use synthetic adapters and local two-peer WebRTC transport:
they do not read/write the desktop clipboard, inject OS input or start capture.

For interactive Windows verification, run matching builds on two PCs with
disposable files. After approval, copy a mixed selection with nested and empty
folders, a Unicode filename and an empty file. Paste into a new Explorer folder
on the other PC. Repeat in reverse using the context menu. Check contents,
the 100 MiB aggregate boundary, cancellation on either PC, and a fresh copy
after reconnect. The separate toolbar transfer still requires host approval.
The release GUI is for manual UAT on two PCs, not an automated OS test.

With Node 24 on `PATH` and the existing server development dependencies restored,
`cargo test --locked -- --include-ignored` also runs the local Socket.IO/RC v2
interoperability regression.

If a running client locks the normal release executable, leave it untouched and
build separately:

```powershell
$env:CARGO_TARGET_DIR = Join-Path $PWD 'target\clipboard-build'
cargo build --locked --release
.\target\clipboard-build\release\m2-remote-control.exe
```

## Validation order

1. Documentation tests.
2. Web locked install, unit tests, and build.
3. Server locked install, default tests, TURN tests, and telemetry tests.
4. Android unit tests and debug assembly.
5. Optional lint diagnostics.
6. Device/browser integration checks.

Record the exact revision and commands with test results.

## Safe local configuration

- Use dedicated test accounts and non-sensitive data for repeatable automated
  tests. Redact personal information before sharing screenshots or logs.
- Do not store secrets in Vite variables, `config.js`, browser local storage, or
  screenshots.
- Use a separate Firebase project when tests need isolation from existing data.
- Keep TURN secrets in server configuration and rotate them after exposure.

See [SECURITY.md](SECURITY.md) and
[the canonical Azure guide](docs/azure-deploy.md) before deployment.
