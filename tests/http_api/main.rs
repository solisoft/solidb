#[path = "../common/mod.rs"]
mod common;

mod api_validation_tests;
mod auth_tests;
mod blob_handlers_tests;
mod changefeed_completeness_tests;
mod cli_user_tests;
mod counter_api_tests;
mod cursor_pagination_tests;
mod db_authorization_tests;
mod foreign_key_api_tests;
mod handlers_tests;
mod http_api_test;
mod import_foreign_keys_tests;
mod jobs_collection_authz_tests;
mod pitr_tests;
mod queue_maintenance_tests;
mod rbac_admin_endpoints_tests;
mod request_limits_tests;
mod role_handlers_tests;
mod route_auth_matrix_tests;
mod scoped_role_tests;
mod script_handlers_tests;
mod websocket_handlers_tests;
