# Toss (native)

Rust with egui. One Windows exe that needs nothing installed.

- **Connecting** (`src/net.rs`): both apps derive the same key from the code with Argon2id. [iroh](https://iroh.computer)
  finds the other computer through n0's public discovery servers and connects directly over QUIC, or through their public
  relays when a network blocks that. A receiver must prove it knows the code before it sees any file name.
- **Downloads** (`src/files.rs`) go to disk as they arrive. The unfinished file is marked for deletion from the start, so
  Windows removes it if the download is cancelled or the app stops for any reason.
- **Folders** (`src/folder.rs`): listed once when added; links to other folders are left out. The receiver gets the list,
  then all files over one stream, and continues at the file and byte where it stopped. Files that changed or can't be read
  are skipped and named. The folder is built in `<name>.N.toss-part` and renamed when complete. After a crash that folder
  stays until the next start, which deletes the ones whose lock file isn't held.
- **Versions**: 0.1.0 knows only files. New fields in messages must be optional; it gets a "newest version" reply for folders.
- **Window**: `src/app.rs`. It uses the fonts that come with Windows.

## Build
Needs Rust (stable, MSVC) and the VS Build Tools. `build.ps1` builds `dist\release\Toss.exe` and runs the self-test on it.
The exe stays under 10 MB so it can be sent over Discord: keep eframe on `glow`, `wgpu` triples the size.

## Test
`toss.exe --selftest` moves files between two copies of the engine over the real network.
`--send CODE file…` and `--get CODE folder` run one side without a window.
`TOSS_DEMO=send:CODE|file` or `get:CODE` opens the window straight into a transfer; `TOSS_DATA` replaces the settings folder.

`release.ps1` builds and tests a version; `-Publish` puts it on GitHub with the source (`publish-source.ps1`).
