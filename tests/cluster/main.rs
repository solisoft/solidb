#[path = "../common/mod.rs"]
mod common;

mod blob_distribution_tests;
mod cluster_tests;
mod coordinator_batch_tests;
mod coordinator_remote_tests;
mod driver_protocol_tests;
mod index_replication_tests;
mod mini_cluster;
mod placement_authority_tests;
mod server_remote_tests;
mod sharded_mutation_tests;
mod sharded_time_travel_tests;
mod sharding_api_tests;
mod sync_handlers_tests;
mod sync_protocol_tests;
mod sync_security_tests;
mod unlogged_write_tests;
mod versioning_replication_tests;
mod writer_commit_tests;
