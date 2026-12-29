# Google Drive Desktop Client for Linux

A Google Drive desktop client for Linux.

**Currently in pre-alpha: Use only for testing purposes.**

Drive Desktop is a Linux app that keeps one folder in **My Drive** in two-way sync with one local folder.

- Sign in through your browser and save your account and folder choices across restarts.
- Review both locations before the first sync. Run later passes with **Sync now**, or enable **Automatic sync** to check every two minutes while the window is open.
- Open a preview of up to eight Google Docs, Sheets, and Slides in your browser. Google-native documents and Drive shortcuts are excluded from the local mirror.
- An interrupted or failed transfer can put the pair in **Needs attention**. The app holds the pair for review before another transfer can start.

## Build and run

You’ll need a Rust toolchain with edition 2024 support, a C compiler, `pkg-config`, GTK 4.10 or later and libadwaita 1.5 or later development libraries, Python 3.11 or later, and `curl`. The engine staging tool supports Linux x86-64 and ARM64. Local verification used x86-64.

Run these commands from the repository root.

```sh
cargo build --locked
python3 tools/fetch-rclone.py
./target/debug/drive-desktop
```

The staging tool verifies the rclone `1.76.0` archive and installs the engine beside the app. For offline staging, pass `--archive /path/to/rclone.zip` with the matching release archive.

## Try a first sync

1. Create a **Desktop app** OAuth client in your Google Cloud project and enable the Google Drive API. If the OAuth app is in Testing, add your Google account as a test user. Keep the downloaded client JSON outside the repository.
2. Click **Sign in with Google**, select the client JSON, and finish signing in through your browser.
3. Choose a disposable My Drive subfolder with an ordinary file, such as a PDF, and an empty, writable local folder.
4. Click **Review first sync**, verify both locations, then click **Start first sync**. After it completes, try a small change with **Sync now**.

**Deletions can propagate in both directions.** Use disposable folders while evaluating the pre-alpha. Sync runs while the window is open. Flatpak packaging and guided recovery are still pending. The **Save shortcut** action has a known issue where the link may be missing from the local folder. The browser preview remains available.

## How it works

The [GTK worker](src/main.rs) runs blocking work off the UI thread. The [SQLite journal](src/journal.rs) records each attempt before the [rclone supervisor](src/rclone/process.rs) launches the child process. rclone keeps the comparison history and handles transfers, conflicts, and deletions. After a crash, the app marks unfinished attempts as unknown and holds the affected pair.

## Verify locally

```sh
cargo test --locked
cargo test --locked -- --include-ignored
cargo clippy --locked --all-targets -- -D warnings
cargo fmt --check
```

Stage rclone before running the full suite. The integration tests use disposable local folders. Some tests require a loopback socket, Linux `/proc`, and pidfd support.

## Contributions

Built with assistance from OpenAI Codex.
