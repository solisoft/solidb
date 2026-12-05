#![cfg(feature = "lua")]

// The `solidb scripts test` runner's own tests live with the CLI crate but
// need the `lua` feature, which its coverage pass does not enable.
#[path = "../../crates/solidb-cli/tests/lua_test_runner.rs"]
mod cli_lua_test_runner;

mod lua_collection_helpers_tests;
mod lua_crypto_tests;
mod lua_db_globals_tests;
mod lua_edges_tests;
mod lua_env_child_tests;
mod lua_error_handling_tests;
mod lua_files_tests;
mod lua_http_helpers_tests;
mod lua_integration_tests;
mod lua_limits_tests;
mod lua_pool_isolation_tests;
mod lua_pool_paths_tests;
mod lua_regex_tests;
mod lua_repl_tests;
mod lua_toolkit_tests;
mod lua_validation_tests;
mod lua_websocket_tests;
mod queue_tests;
mod script_optimization_test;
mod scripting_tests;
mod scripts_cli_tests;
mod support;
mod verify_lua_time;
