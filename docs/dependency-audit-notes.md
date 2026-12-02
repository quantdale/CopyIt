# Desktop dependency audit

Reviewed 2026-12-02 on Windows with Rust 1.93.1. The desktop ships only for Windows. `cargo audit` scans the all-platform `Cargo.lock`; use `cargo tree --locked --target x86_64-pc-windows-msvc -i <crate>` to check reachability.

| Finding | Desktop disposition |
| --- | --- |
| RUSTSEC-2026-0459, bundled SQLite | Updated `rusqlite` to 0.41.1 and `libsqlite3-sys` to 0.39.1. No V1 schema change. |
| RUSTSEC-2026-0592, `url` | Updated the transitive lockfile entry to 2.5.9. |
| Yanked `clipboard-win` 5.4.1 | Updated the transitive lockfile entry to 5.4.3. |
| RUSTSEC-2026-0194 and -0195, `quick-xml` | Pre-existing exception: absent from the Windows dependency graph. |
| RUSTSEC-2026-0257, `webbrowser` | Pre-existing exception: the Windows implementation does not use the affected Unix `BROWSER` launcher. |

After these updates, `cargo audit` returned exit 0 with ten allowed warnings. Warnings remain visible, including Windows-reachable unmaintained `paste` and `ttf-parser`. The remainder involve other-platform dependency chains. There is no new advisory exception. Upgrading the pinned egui/eframe stack is a separate compatibility change.

The companion native-host checkout (`CopyIt-brwsr-ext` at `fa584f1`) is independently versioned. Its checked-in lockfile still resolves `libsqlite3-sys` 0.30.1, and auditing that checkout separately still reports RUSTSEC-2026-0459. The desktop lockfile fix does not remediate the host. A Windows native-messaging smoke test used that host solely to verify V1 database and vault interoperability; it did not certify the companion's dependency posture.
