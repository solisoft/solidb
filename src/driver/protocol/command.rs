use super::types::IsolationLevel;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Command {
    Auth {
        database: String,
        username: String,
        password: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        api_key: Option<String>,
    },
    Ping,
    ListDatabases,
    CreateDatabase {
        name: String,
    },
    DeleteDatabase {
        name: String,
    },
    ListCollections {
        database: String,
    },
    CreateCollection {
        database: String,
        name: String,
        #[serde(rename = "type")]
        collection_type: Option<String>,
    },
    DeleteCollection {
        database: String,
        name: String,
    },
    CollectionStats {
        database: String,
        name: String,
    },
    Get {
        database: String,
        collection: String,
        key: String,
    },
    Insert {
        database: String,
        collection: String,
        key: Option<String>,
        document: Value,
    },
    Update {
        database: String,
        collection: String,
        key: String,
        document: Value,
        #[serde(default)]
        merge: bool,
    },
    Delete {
        database: String,
        collection: String,
        key: String,
    },
    List {
        database: String,
        collection: String,
        limit: Option<usize>,
        offset: Option<usize>,
    },
    Query {
        database: String,
        sdbql: String,
        bind_vars: Option<std::collections::HashMap<String, Value>>,
        /// Memoize the result for read-only queries (same as HTTP `/cursor`
        /// `cache`). Defaults to true so older clients keep the cached path.
        /// Set false to force a real execution — used by Soli's
        /// `SOLI_DB_NO_QUERY_CACHE=1` diagnostic.
        #[serde(default = "default_true")]
        cache: bool,
    },
    Explain {
        database: String,
        sdbql: String,
        bind_vars: Option<std::collections::HashMap<String, Value>>,
    },
    CreateIndex {
        database: String,
        collection: String,
        name: String,
        fields: Vec<String>,
        #[serde(default)]
        unique: bool,
        #[serde(default)]
        sparse: bool,
    },
    DeleteIndex {
        database: String,
        collection: String,
        name: String,
    },
    ListIndexes {
        database: String,
        collection: String,
    },
    /// Compare a collection's indexes with its documents (read-only).
    CheckIndexes {
        database: String,
        collection: String,
    },
    /// The foreign keys declared on a collection, and those that refer to it.
    ListForeignKeys {
        database: String,
        collection: String,
    },
    /// Declare that `field` holds the `_key` (or, with `by: "id"`, the
    /// `_id`) of a document of `references`.
    CreateForeignKey {
        database: String,
        collection: String,
        field: String,
        references: String,
        /// "restrict" (the default), "cascade" or "set_null".
        #[serde(default)]
        on_delete: Option<String>,
        #[serde(default)]
        by: Option<String>,
        #[serde(default)]
        name: Option<String>,
    },
    DeleteForeignKey {
        database: String,
        collection: String,
        name: String,
    },
    /// The documents a foreign key would be refused for.
    CheckForeignKey {
        database: String,
        collection: String,
        field: String,
        references: String,
        #[serde(default)]
        by: Option<String>,
    },
    /// The counter fields of a collection, each with its state
    /// (`storage::counters`).
    ListCounters {
        database: String,
        collection: String,
    },
    /// Declare that the database numbers a field on insert. `counter` is
    /// the body of `POST …/collection/{name}/counters`.
    CreateCounter {
        database: String,
        collection: String,
        counter: crate::storage::collection::counters::CounterSpec,
    },
    DeleteCounter {
        database: String,
        collection: String,
        field: String,
    },
    /// Make `next` the number the next insert gets.
    SetCounterNext {
        database: String,
        collection: String,
        field: String,
        next: u64,
    },
    /// Hand the numbering to `node`. With `force`, take it for the node
    /// that receives the command, without the node that numbers.
    MoveCounter {
        database: String,
        collection: String,
        field: String,
        #[serde(default)]
        node: Option<String>,
        #[serde(default)]
        force: bool,
    },
    BeginTransaction {
        database: String,
        #[serde(default)]
        isolation_level: IsolationLevel,
    },
    CommitTransaction {
        tx_id: String,
    },
    RollbackTransaction {
        tx_id: String,
    },
    TransactionCommand {
        tx_id: String,
        command: Box<Command>,
    },
    /// A whole transaction in one request: begin, run `steps` in order in
    /// it, commit. A step that fails, or a step with `require_rows` whose
    /// query returns no row, rolls it back. Saves the round trips of
    /// `begin_transaction`, one `transaction_command` per step, and the
    /// commit.
    RunTransaction {
        database: String,
        #[serde(default)]
        isolation_level: IsolationLevel,
        steps: Vec<TransactionStep>,
    },
    Batch {
        commands: Vec<Command>,
    },
    BulkInsert {
        database: String,
        collection: String,
        documents: Vec<Value>,
    },
    CreateScript {
        database: String,
        name: String,
        path: String,
        #[serde(default)]
        methods: Vec<String>,
        code: String,
        description: Option<String>,
        collection: Option<String>,
    },
    ListScripts {
        database: String,
    },
    GetScript {
        database: String,
        script_id: String,
    },
    UpdateScript {
        database: String,
        script_id: String,
        name: Option<String>,
        path: Option<String>,
        methods: Option<Vec<String>>,
        code: Option<String>,
        description: Option<String>,
    },
    DeleteScript {
        database: String,
        script_id: String,
    },
    GetScriptStats,
    ListTriggers {
        database: String,
    },
    ListCollectionTriggers {
        database: String,
        collection: String,
    },
    CreateTrigger {
        database: String,
        name: String,
        collection: String,
        events: Vec<String>,
        script_path: String,
        filter: Option<String>,
        queue: Option<String>,
        priority: Option<i32>,
        max_retries: Option<u32>,
        #[serde(default = "default_true")]
        enabled: bool,
    },
    GetTrigger {
        database: String,
        trigger_id: String,
    },
    UpdateTrigger {
        database: String,
        trigger_id: String,
        name: Option<String>,
        events: Option<Vec<String>>,
        script_path: Option<String>,
        filter: Option<String>,
        queue: Option<String>,
        priority: Option<i32>,
        max_retries: Option<u32>,
        enabled: Option<bool>,
    },
    DeleteTrigger {
        database: String,
        trigger_id: String,
    },
    ToggleTrigger {
        database: String,
        trigger_id: String,
    },
    ListEnvVars {
        database: String,
    },
    SetEnvVar {
        database: String,
        key: String,
        value: String,
    },
    DeleteEnvVar {
        database: String,
        key: String,
    },
    ListRoles,
    CreateRole {
        name: String,
        permissions: Vec<String>,
    },
    GetRole {
        name: String,
    },
    UpdateRole {
        name: String,
        permissions: Vec<String>,
    },
    DeleteRole {
        name: String,
    },
    ListUsers,
    CreateUser {
        username: String,
        password: String,
        #[serde(default)]
        roles: Vec<String>,
    },
    DeleteUser {
        username: String,
    },
    GetUserRoles {
        username: String,
    },
    AssignRole {
        username: String,
        role: String,
        database: Option<String>,
    },
    RevokeRole {
        username: String,
        role: String,
    },
    GetCurrentUserPermissions,
    GetCurrentUser,
    ListApiKeys,
    CreateApiKey {
        name: String,
        #[serde(default)]
        permissions: Vec<String>,
        expires_at: Option<i64>,
    },
    DeleteApiKey {
        key_id: String,
    },
    ClusterStatus,
    ClusterInfo,
    ClusterRemoveNode {
        node_id: String,
    },
    ClusterRebalance,
    ClusterCleanup,
    ClusterReshard {
        database: String,
        shards: u32,
    },
    TruncateCollection {
        database: String,
        collection: String,
    },
    CompactCollection {
        database: String,
        collection: String,
    },
    PruneCollection {
        database: String,
        collection: String,
        /// RFC 3339 cutoff: documents whose UUIDv7 key predates it are deleted
        /// (auto-generated keys; other keys are left alone).
        /// Required; optional on the wire so older clients still decode.
        #[serde(default)]
        older_than: Option<String>,
    },
    RecountCollection {
        database: String,
        collection: String,
    },
    RepairCollection {
        database: String,
        collection: String,
    },
    GetCollectionSharding {
        database: String,
        collection: String,
    },
    ExportCollection {
        database: String,
        collection: String,
    },
    ImportCollection {
        database: String,
        collection: String,
        documents: Vec<Value>,
    },
    SetCollectionSchema {
        database: String,
        collection: String,
        schema: Value,
    },
    GetCollectionSchema {
        database: String,
        collection: String,
    },
    DeleteCollectionSchema {
        database: String,
        collection: String,
    },
    /// The field rules of a collection: what it asks of top-level fields
    /// of its documents (`storage::field_rules`).
    GetFieldRules {
        database: String,
        collection: String,
    },
    /// Declare a collection's field rules in place of those it had; an
    /// empty list removes them.
    SetFieldRules {
        database: String,
        collection: String,
        rules: Vec<crate::storage::field_rules::FieldRule>,
    },
    RebuildIndexes {
        database: String,
        collection: String,
    },
    HybridSearch {
        database: String,
        collection: String,
        vector: Vec<f32>,
        text_query: String,
        vector_index: String,
        fulltext_field: String,
        #[serde(default)]
        vector_weight: Option<f32>,
        #[serde(default)]
        text_weight: Option<f32>,
        #[serde(default)]
        limit: Option<u32>,
        #[serde(default)]
        fusion: Option<String>,
    },
    GraphNeighbors {
        database: String,
        edge_collection: String,
        seeds: serde_json::Value,
        #[serde(default)]
        options: Option<serde_json::Value>,
    },
    GraphRag {
        database: String,
        seed_collection: String,
        vector_index: String,
        edge_collection: String,
        query_vector: Vec<f32>,
        #[serde(default)]
        options: Option<serde_json::Value>,
    },
    CommunitySearch {
        database: String,
        query_text: String,
        #[serde(default)]
        options: Option<serde_json::Value>,
    },
    CreateGeoIndex {
        database: String,
        collection: String,
        name: String,
        field: String,
    },
    ListGeoIndexes {
        database: String,
        collection: String,
    },
    DeleteGeoIndex {
        database: String,
        collection: String,
        name: String,
    },
    GeoNear {
        database: String,
        collection: String,
        field: String,
        latitude: f64,
        longitude: f64,
        radius: Option<f64>,
        limit: Option<i32>,
    },
    GeoWithin {
        database: String,
        collection: String,
        field: String,
        polygon: Vec<(f64, f64)>,
    },
    CreateVectorIndex {
        database: String,
        collection: String,
        name: String,
        field: String,
        dimensions: i32,
        metric: Option<String>,
        ef_construction: Option<i32>,
        m: Option<i32>,
    },
    ListVectorIndexes {
        database: String,
        collection: String,
    },
    DeleteVectorIndex {
        database: String,
        collection: String,
        name: String,
    },
    VectorSearch {
        database: String,
        collection: String,
        index_name: String,
        vector: Vec<f32>,
        limit: Option<i32>,
        ef_search: Option<i32>,
        filter: Option<String>,
    },
    QuantizeVectorIndex {
        database: String,
        collection: String,
        index_name: String,
    },
    DequantizeVectorIndex {
        database: String,
        collection: String,
        index_name: String,
    },
    CreateTtlIndex {
        database: String,
        collection: String,
        name: String,
        field: String,
        expire_after_seconds: i64,
    },
    ListTtlIndexes {
        database: String,
        collection: String,
    },
    DeleteTtlIndex {
        database: String,
        collection: String,
        name: String,
    },
    CreateColumnar {
        database: String,
        name: String,
        columns: Vec<Value>,
    },
    ListColumnar {
        database: String,
    },
    GetColumnar {
        database: String,
        collection: String,
    },
    DeleteColumnar {
        database: String,
        collection: String,
    },
    InsertColumnar {
        database: String,
        collection: String,
        rows: Vec<Value>,
    },
    AggregateColumnar {
        database: String,
        collection: String,
        aggregations: Vec<Value>,
        group_by: Option<Vec<String>>,
        filter: Option<String>,
    },
    QueryColumnar {
        database: String,
        collection: String,
        columns: Option<Vec<String>>,
        filter: Option<String>,
        order_by: Option<String>,
        limit: Option<i32>,
        /// Rows to skip, after the order. Left out by older clients.
        #[serde(default)]
        offset: Option<i32>,
    },
    CreateColumnarIndex {
        database: String,
        collection: String,
        column: String,
    },
    ListColumnarIndexes {
        database: String,
        collection: String,
    },
    DeleteColumnarIndex {
        database: String,
        collection: String,
        column: String,
    },
    /// Delete rows of a columnar collection: by `ids`, or those a `filter`
    /// keeps (JSON, as `QueryColumnar` takes). Exactly one of the two.
    DeleteColumnarRows {
        database: String,
        collection: String,
        ids: Option<Vec<String>>,
        filter: Option<String>,
    },
    /// Delete every row of a columnar collection, keeping its columns.
    TruncateColumnar {
        database: String,
        collection: String,
    },
    /// Merge the blocks of a columnar collection that are smaller than
    /// they could be. The rows do not change.
    CompactColumnar {
        database: String,
        collection: String,
    },
    /// Add a column to a columnar collection: `column` is a column
    /// definition as at creation (`name`, `data_type`), nullable.
    AddColumnarColumn {
        database: String,
        collection: String,
        column: Value,
    },
    /// Drop a column of a columnar collection, with its values.
    DropColumnarColumn {
        database: String,
        collection: String,
        column: String,
    },
    /// Rename a column of a columnar collection to `name`.
    RenameColumnarColumn {
        database: String,
        collection: String,
        column: String,
        name: String,
    },
    /// Set how long a columnar collection keeps its rows; no `seconds`
    /// keeps every row.
    SetColumnarRetention {
        database: String,
        collection: String,
        #[serde(default)]
        seconds: Option<u64>,
    },
}

fn default_true() -> bool {
    true
}

impl Command {
    /// Database this command targets, when it carries one. Global commands
    /// (database/role/user/key/cluster management) return `None`.
    pub fn database(&self) -> Option<&str> {
        use Command::*;
        match self {
            ListCollections { database }
            | CreateCollection { database, .. }
            | DeleteCollection { database, .. }
            | CollectionStats { database, .. }
            | Get { database, .. }
            | Insert { database, .. }
            | Update { database, .. }
            | Delete { database, .. }
            | List { database, .. }
            | Query { database, .. }
            | Explain { database, .. }
            | CreateIndex { database, .. }
            | DeleteIndex { database, .. }
            | ListIndexes { database, .. }
            | ListForeignKeys { database, .. }
            | CheckIndexes { database, .. }
            | CreateForeignKey { database, .. }
            | DeleteForeignKey { database, .. }
            | CheckForeignKey { database, .. }
            | ListCounters { database, .. }
            | CreateCounter { database, .. }
            | DeleteCounter { database, .. }
            | SetCounterNext { database, .. }
            | MoveCounter { database, .. }
            | BeginTransaction { database, .. }
            | BulkInsert { database, .. }
            | CreateScript { database, .. }
            | ListScripts { database }
            | GetScript { database, .. }
            | UpdateScript { database, .. }
            | DeleteScript { database, .. }
            | ListTriggers { database }
            | ListCollectionTriggers { database, .. }
            | CreateTrigger { database, .. }
            | GetTrigger { database, .. }
            | UpdateTrigger { database, .. }
            | DeleteTrigger { database, .. }
            | ToggleTrigger { database, .. }
            | ListEnvVars { database }
            | SetEnvVar { database, .. }
            | DeleteEnvVar { database, .. }
            | ClusterReshard { database, .. }
            | TruncateCollection { database, .. }
            | CompactCollection { database, .. }
            | PruneCollection { database, .. }
            | RecountCollection { database, .. }
            | RepairCollection { database, .. }
            | GetCollectionSharding { database, .. }
            | ExportCollection { database, .. }
            | ImportCollection { database, .. }
            | SetCollectionSchema { database, .. }
            | GetCollectionSchema { database, .. }
            | DeleteCollectionSchema { database, .. }
            | GetFieldRules { database, .. }
            | SetFieldRules { database, .. }
            | RebuildIndexes { database, .. }
            | HybridSearch { database, .. }
            | GraphNeighbors { database, .. }
            | GraphRag { database, .. }
            | CommunitySearch { database, .. }
            | CreateGeoIndex { database, .. }
            | ListGeoIndexes { database, .. }
            | DeleteGeoIndex { database, .. }
            | GeoNear { database, .. }
            | GeoWithin { database, .. }
            | CreateVectorIndex { database, .. }
            | ListVectorIndexes { database, .. }
            | DeleteVectorIndex { database, .. }
            | VectorSearch { database, .. }
            | QuantizeVectorIndex { database, .. }
            | DequantizeVectorIndex { database, .. }
            | CreateTtlIndex { database, .. }
            | ListTtlIndexes { database, .. }
            | DeleteTtlIndex { database, .. }
            | CreateColumnar { database, .. }
            | ListColumnar { database }
            | GetColumnar { database, .. }
            | DeleteColumnar { database, .. }
            | InsertColumnar { database, .. }
            | AggregateColumnar { database, .. }
            | QueryColumnar { database, .. }
            | CreateColumnarIndex { database, .. }
            | ListColumnarIndexes { database, .. }
            | DeleteColumnarIndex { database, .. }
            | DeleteColumnarRows { database, .. }
            | TruncateColumnar { database, .. }
            | SetColumnarRetention { database, .. }
            | CompactColumnar { database, .. }
            | AddColumnarColumn { database, .. }
            | DropColumnarColumn { database, .. }
            | RenameColumnarColumn { database, .. } => Some(database),
            TransactionCommand { command, .. } => command.database(),
            RunTransaction { database, .. } => Some(database),
            _ => None,
        }
    }

    /// Permission this command requires, mirroring the HTTP authz
    /// middleware's mapping (reads → Read; mutations → Write; truncate /
    /// drop-collection and global management commands → Admin).
    /// Returns `None` for commands exempt from the per-command check:
    /// Auth/Ping, Batch (inner commands are re-dispatched individually),
    /// commit/rollback (their mutations were checked when issued), and
    /// self-introspection.
    pub fn required_action(&self) -> Option<crate::server::authorization::PermissionAction> {
        use crate::server::authorization::PermissionAction as A;
        use Command::*;
        match self {
            Auth { .. }
            | Ping
            | Batch { .. }
            | CommitTransaction { .. }
            | RollbackTransaction { .. }
            | GetCurrentUser
            | GetCurrentUserPermissions => None,

            TransactionCommand { command, .. } => command.required_action(),
            // The strongest any step needs; each step is checked again on
            // its own as it runs (a query that writes is upgraded there).
            RunTransaction { steps, .. } => Some(
                if steps
                    .iter()
                    .any(|s| s.command.required_action() == Some(A::Write))
                {
                    A::Write
                } else {
                    A::Read
                },
            ),

            // Reads. Mutating SDBQL via `Query` is upgraded to Write in
            // `handle_query`, same as the HTTP /cursor endpoint.
            ListDatabases
            | ListCollections { .. }
            | CollectionStats { .. }
            | Get { .. }
            | List { .. }
            | Query { .. }
            | Explain { .. }
            | ListIndexes { .. }
            | ListForeignKeys { .. }
            | ListCounters { .. }
            | CheckForeignKey { .. }
            | CheckIndexes { .. }
            | ListScripts { .. }
            | GetScript { .. }
            | GetScriptStats
            | ListTriggers { .. }
            | ListCollectionTriggers { .. }
            | GetTrigger { .. }
            | GetCollectionSharding { .. }
            | ExportCollection { .. }
            | GetCollectionSchema { .. }
            | GetFieldRules { .. }
            | HybridSearch { .. }
            | CommunitySearch { .. }
            | ListGeoIndexes { .. }
            | GeoNear { .. }
            | GeoWithin { .. }
            | ListVectorIndexes { .. }
            | VectorSearch { .. }
            | ListTtlIndexes { .. }
            | ListColumnar { .. }
            | GetColumnar { .. }
            | AggregateColumnar { .. }
            | QueryColumnar { .. }
            | ListColumnarIndexes { .. } => Some(A::Read),

            // Graph expansion lazily creates the `_from`/`_to` indexes an edge
            // collection needs, so it is a Write — same as its HTTP
            // counterparts, which fall through to Write for lack of a
            // read-semantics suffix. `CommunitySearch` only reads a prior
            // build's output, so it stays a Read (as does `POST
            // /graph/community/search`, matched by the `/search` suffix).
            GraphNeighbors { .. } | GraphRag { .. } => Some(A::Write),

            // Irreversible bulk destruction — Admin, same as HTTP
            TruncateCollection { .. }
            | DeleteCollection { .. }
            | DeleteColumnar { .. }
            | TruncateColumnar { .. }
            | SetColumnarRetention { .. }
            | AddColumnarColumn { .. }
            | DropColumnarColumn { .. }
            | RenameColumnarColumn { .. } => Some(A::Admin),

            // What numbers a counter gives — Admin, same as HTTP
            CreateCounter { .. }
            | DeleteCounter { .. }
            | SetCounterNext { .. }
            | MoveCounter { .. } => Some(A::Admin),

            // `_env` holds provider credentials, so reading it is an Admin
            // operation on this database — matching the HTTP env endpoints.
            // Listing used to be a plain Read (SEC-176).
            ListEnvVars { .. } | SetEnvVar { .. } | DeleteEnvVar { .. } => Some(A::Admin),

            // Installing or changing server-side code. The HTTP router
            // requires Admin for `POST/PUT/DELETE /_api/database/{db}/scripts`
            // and `/services` (`authz_middleware::is_script_or_service_mutation`);
            // these commands fell through to the `_ => Write` arm below, so
            // the driver was a way around that gate. A trigger names a script
            // to run, and trigger dispatch executes it with the `_system`
            // admin identity, so trigger mutations belong here too.
            CreateScript { .. }
            | UpdateScript { .. }
            | DeleteScript { .. }
            | CreateTrigger { .. }
            | UpdateTrigger { .. }
            | DeleteTrigger { .. }
            // Enabling a trigger starts its script running as admin
            // (card #1286), as the HTTP `…/triggers/{id}/toggle` now is.
            | ToggleTrigger { .. } => Some(A::Admin),

            // Global management commands — Admin (and denied outright for
            // database-scoped API keys since database() is None)
            CreateDatabase { .. }
            | DeleteDatabase { .. }
            | ListRoles
            | CreateRole { .. }
            | GetRole { .. }
            | UpdateRole { .. }
            | DeleteRole { .. }
            | ListUsers
            | CreateUser { .. }
            | DeleteUser { .. }
            | GetUserRoles { .. }
            | AssignRole { .. }
            | RevokeRole { .. }
            | ListApiKeys
            | CreateApiKey { .. }
            | DeleteApiKey { .. }
            | ClusterStatus
            | ClusterInfo
            | ClusterRemoveNode { .. }
            | ClusterRebalance
            | ClusterCleanup
            | ClusterReshard { .. } => Some(A::Admin),

            // Everything else writes data
            _ => Some(A::Write),
        }
    }
}

/// One step of [`Command::RunTransaction`]: an `insert`, `update`, `delete`
/// or `query`, as it would be sent inside `transaction_command`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransactionStep {
    pub command: Command,
    /// Roll the transaction back if this step's query returns no row: a
    /// debit filtered on the balance that matched nothing.
    #[serde(default)]
    pub require_rows: bool,
}

#[cfg(test)]
mod tests {
    use super::Command;
    use crate::server::authorization::PermissionAction;

    /// Card #1286: a trigger runs its script as `_system` with the admin
    /// role, so every command that creates, changes, removes or enables one
    /// needs Admin, as installing a script does. Reading them stays a Read.
    #[test]
    fn trigger_changes_need_admin_and_reads_need_read() {
        let db = || "shop".to_string();
        let id = || "t1".to_string();
        let toggle = Command::ToggleTrigger {
            database: db(),
            trigger_id: id(),
        };
        let delete = Command::DeleteTrigger {
            database: db(),
            trigger_id: id(),
        };
        for command in [toggle, delete] {
            assert_eq!(
                command.required_action(),
                Some(PermissionAction::Admin),
                "{command:?}"
            );
        }
        let list = Command::ListTriggers { database: db() };
        assert_eq!(list.required_action(), Some(PermissionAction::Read));
    }
}
