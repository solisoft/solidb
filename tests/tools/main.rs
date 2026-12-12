//! The command-line tools of this build (`solidb-dump`, `solidb-restore`,
//! `solidb-repl`) run as processes, against throwaway servers and against a
//! scripted HTTP server, judged by their output, their exit status and what
//! ends up stored.
//!
//! Unix only: the servers are stopped with SIGTERM, which `libc` does not
//! offer on Windows (whose CI only checks that the code compiles).
#![cfg(unix)]

mod dump_cli_tests;
mod integrity_tests;
mod mock_dump_tests;
mod mock_restore_tests;
mod repl_tests;
mod restore_formats_tests;
mod roundtrip_tests;
mod server_cli_tests;
mod shard_validation_tests;
mod support;
