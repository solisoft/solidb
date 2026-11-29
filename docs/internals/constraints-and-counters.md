# Field Rules, Foreign Keys & Counter Fields

## Field rules

A collection declares what it asks of top-level fields of its documents:
required, a type, bounds, a list of values (`storage/field_rules.rs`; stored
under `_stats:field_rules`; `Collection::set_field_rules` and friends in
`collection/schema.rs`; endpoints in `server/handlers/schema.rs`). Unlike a
JSON schema, rules keep the raw write path.

Rules that keep it sound:

- **The rules live in `IndexMetaSnapshot`**, and their fields are among its
  `read_fields`: the view the raw path decodes (`raw_write::indexed_view`)
  holds them, and `Collection::check_field_rules` runs on it in
  `insert_raw`, `insert_batch_raw` and `merge_update_raw`. Setting rules
  calls `invalidate_index_meta`, after the write.
- **The decoded path checks them through the schema validator**:
  `get_cached_schema_validator` returns a validator when the collection has
  a schema *or* rules, so every site that validates a schema checks the
  rules, with the same error (`field_rules::refused`). A validator is
  therefore present for a collection with rules alone: code that asks
  "is there a schema" for another reason must ask `stored_schema()`.
- **One function decides**, `field_rules::broken`, on both paths: the raw
  path's answer and error are the decoded path's
  (`raw_writes_are_held_to_the_field_rules` compares replies and stored
  bytes).
- **A write path with no validator of its own calls
  `Collection::validate_written`** on the whole document (schema and
  rules): `insert_tx`, `update_tx_guarded` and `upsert_batch` do. Until
  card #946 they checked nothing, so a transaction stored what an insert
  refused. A new write path validates one way or the other.
- A replicated write is not checked (`active_field_rules` returns nothing
  inside `foreign_keys::unchecked`): the origin accepted it.
- **Rules and the JSON schema travel whole** (`Operation::SetFieldRules`,
  `SetSchema`: the payload replaces what the peer holds, an empty list or
  no payload removes it; `SyncMessage::FullSyncValidation` in a full sync,
  before the documents; both operations are in `in_full_sync`). Every
  transport sets them through `sync::validation` (`set_field_rules`,
  `set_schema`), which writes the log: the HTTP handlers and the driver's
  `set_field_rules` / `set_collection_schema` do. A schema given when a
  collection is created (`collections/lifecycle.rs`) is logged after the
  creation (`sync::validation::log_schema`). A replicated write is checked against neither
  (`get_cached_schema_validator` answers nothing inside
  `foreign_keys::unchecked`): it may be older than the schema.
  `solidb-dump` writes a `field_rules` and a `schema` record per
  collection and `solidb-restore` declares them after the data
  (`declare_validations`): a document stored before a rule existed would
  be refused on its way back in.

## Foreign keys

A child collection declares that a top-level field holds the `_key` of a
document of a parent collection of its database, or null
(`storage/foreign_keys.rs`, `storage/collection/references.rs`; stored on the
child under `_stats:foreign_keys`; endpoints in
`server/handlers/foreign_keys.rs`). A write that sets the reference checks the
parent (`Collection::check_references`); a delete in a referenced collection
finds the children through the index on the field and is refused, deletes
them or nulls their field (`on_delete`) in the same batch, by going through
the commit path (`Collection::delete_referenced` → `group_commit::prepare` →
`foreign_keys::check_operations`, which is also what checks a transaction's
commit as a whole).

Rules that keep it sound:

- **The gate, one per database, before any key lock.** Every write to a
  collection that takes part in a key holds it shared
  (`Collection::enter_gate`, taken in `with_key_locked` and at the top of
  each batch path); a delete in a referenced collection holds it exclusively
  and takes no key lock of its own. A new write path that calls `lock_keys`
  directly must call `enter_gate` first, and a new delete path must branch on
  `Collection::referenced()` as `delete`, `delete_batch` and the TTL reaper do.
- A document write that reaches storage without `check_references` (on the
  decoded value, or on the indexed view, which holds the field as long as the
  key's index exists) is unchecked. `raw_write_ready` refuses the raw path
  when the view would not hold the field.
- What a collection has to do with foreign keys is cached per handle and per
  database against an epoch (`foreign_keys::bump_epoch`): anything that adds
  or removes a key, or drops a collection or database that takes part in one,
  must move it.
- A cascade reaches the other collections through the engine's own handle
  caches (`foreign_keys::resolve`), never a handle built aside: counts,
  change events and vector indexes live on the cached one.
- The field holds the parent's `_key`, or with `by: "id"` its `_id` in
  either form (`coll/key`, `db:coll/key`) — the default for an edge's
  `_from` / `_to`. `foreign_keys::reference` is the one place that reads a
  reference out of a document, and `referring_values` the one that says
  which index values name a parent: a new form goes in both.
- **Replication.** Storage reports what a delete cascaded into
  (`StorageEngine::observe_cascades`; `create_router` appends those writes
  to the replication log, which is otherwise fed above storage). The same
  observer is told of every write a transaction's commit stored
  (`group_commit::prepare` with `whole`, from `StorageEngine::prepare_commit`),
  taken after the commit's inserts were numbered: no handler logs those,
  and until this they were never replicated. Only while the log is active
  (`observe_commits_when`). A write made outside a transaction is logged by
  its handler and calls `prepare` with `whole: false`: passing `true` there
  would log it twice. A key's
  definition travels as `CreateForeignKey` / `DropForeignKey`
  (`Collection::apply_foreign_key`). Every write a replication path applies
  must run inside `foreign_keys::unchecked`, which makes the collection
  behave as if it had no key: entries arrive out of order, and a cascade
  arrives as its own entries. A new apply path that forgets it will refuse
  or repeat what the origin did.
- A full sync sends each collection's foreign keys and indexes
  (`SyncMessage::FullSyncDefinitions`, `Collection::index_specs`): a
  definition made while the replication log was deferred is in no log.
- **A field that names documents of several collections** has one key
  per collection, by `_id`, each listing the others in `also`
  (`Collection::add_foreign_keys_to`, `references` as a list over HTTP).
  `foreign_keys::reference` answers "not mine" for a value that names a
  collection of `also`: the key of that collection checks it. So a key
  dropped from such a group leaves its collection's references
  unchecked, and anything that reads a reference without going through
  `reference` would refuse the siblings' values.
- **A deferred load** (`foreign_keys::deferring`, the import's
  `?foreign_keys=defer`): `check_references` looks no parent up on that
  thread, and the caller checks afterwards (`foreign_key_orphans`).
  Unlike `unchecked` it switches nothing else off: schema, field rules,
  counters and unique values are checked, and a delete still restricts or
  cascades. A new child-side check has to go through `check_references`
  to be deferred with the others.
- Sharded collections are refused (`num_shards > 0`; a stored configuration
  with no shard, which setting a collection's properties leaves behind, is
  not sharding).
- `solidb-dump` writes `foreign_key` records and `solidb-restore` declares
  them after the data, releasing the keys around a `--drop`.

| Variable | Default | Effect |
|---|---|---|
| `SOLIDB_FK_MAX_CASCADE` | 100000 | Documents one delete may cascade into (deleted or nulled) before it is refused. |
| `SOLIDB_CONSTRAINT_CHECK_SECS` | unset (off) | Seconds between two passes of `storage/constraint_check.rs`: the orphan check of every foreign key and the duplicate check of every unique index, reported as a warning and as `solidb_fk_orphans` / `solidb_unique_duplicates` on `/metrics`. The decision of card #851: constraints hold per node, multi-master stays, what concurrent writes on two nodes leave is detected, not prevented. A pass reads the collections concerned whole. |

## Counter fields

A `document` or `edge` collection declares that a top-level field is
numbered by the database on insert (`storage/counters.rs` for the definition and the rules,
`storage/collection/counters.rs` for the collection side, `sync/counters.rs`
for what is logged; endpoints in `server/handlers/counters.rs`). Each insert
gets the next number, never twice the same and with no gap; the number may
restart each day, week, month or year of a timezone, between a prefix and a
suffix that hold the date. Definitions are stored on the collection under
`_stats:counters`, each counter's state (`next`, the `date` of the last
number, an `epoch`) under `_stats:counter:<field>`.

Rules that keep it sound:

- **The state is written in the batch that stores the numbered documents**
  (`Numbering::stage`, `Collection::write_numbered`), never apart: that is
  what gives a number back when a write is refused or lost. Nothing is kept
  in memory; the state is read under the lock.
- **A durable insert is synced after it leaves the lock**: the write goes
  in unsynced under the lock (`Kv::write_unsynced`, which on solistore
  with `SOLIDB_DURABILITY=full` is the one write that waits for no fsync),
  takes a stamp (`counters::WalSync::wrote`),
  and `Numbering::settle`, which every non-transactional numbered write
  ends with, waits for a sync that covers it; the inserts waiting share
  one. Sound because a log is durable up to a point: what a power loss
  takes is the latest numbers, never one in the middle. The stamp must be
  taken after the write has returned, and nothing may acknowledge the
  insert before `settle`. With `SOLIDB_DURABILITY=full` every numbered
  insert goes that way, whatever the counter's `durable`
  (`Kv::syncs_every_write`): written as any other write it would be
  fsynced under the lock, and the inserts waiting for the lock would share
  nothing (about 450 a second whatever the clients, card #943). A new
  numbered write must go through `write_numbered`. Measured over HTTP, on
  either engine: 453 → 1,712 inserts a second from 8 clients, 3,466 from
  32; with `full`, 462 → 3,482 from 32.
- **One lock per collection, held from the number to the write**
  (`KsState::hold_counter_lock`, a value that can cross threads like the
  commit gates). Order: foreign-key gate, commit gates (commits only), then
  per collection in name order the counter lock, the key locks, the unique
  stripes. A number must be in the document before its unique values are
  read and before it is serialized: `insert_batch` numbers before its
  second pass when a counter exists.
- **Every path that creates a document numbers it or refuses.**
  `insert_internal`, `insert_or_replace` (for a key that is not stored) and
  `insert_batch` number; a transaction's inserts are numbered when its
  commit is prepared (`number_operations`, before
  `lock_for_transaction_reading`), the number carried into the updates the
  transaction made to the same key, and a key inserted then deleted takes
  none; `upsert_batch` takes the lock before its keys and numbers the
  documents whose key was not stored (`number_holding`);
  `raw_write_ready` sends the collection the decoded way. A new insert path
  must do one of the two.
- **The client neither sets nor changes the field**: `expect_numbers` /
  `refuse_given_numbers` on insert, `numbers_unchanged` in
  `write_update_core`, `update_batch_guarded`, `upsert_batch` and
  `update_tx_guarded`,
  `keep_numbers` where a replace would drop it. An update path that reaches
  storage without one of them lets a number be rewritten.
- **A replicated write is not numbered**: `Collection::counters` returns
  nothing inside `foreign_keys::unchecked`, which every apply path runs in.
  The numbers travel in the documents.
- **One node numbers** (`CounterDef::node`, checked by `check_owner` under
  the lock). It is pinned only when the instance was given `--node-id`
  (`StorageEngine::set_local_node`): an id made up at startup names
  nothing. The numbering moves by a handover the owner makes
  (`move_counter`), which stops it numbering in the same write and
  replicates the exact state; a peer's state is otherwise only as fresh as
  the last record it was sent. When the owner is lost, another node takes
  the counter (`take_over_counter`, `force` on the node endpoint): it reads
  the numbers back out of the documents it holds (`CounterDef::parse`,
  which must read every value `render` writes) and goes on after the
  highest of the current period. That is best effort by nature: a number
  given to a document that was not replicated is given again, and
  replication does not check unique values when that document arrives.
- **Records are applied in any order** (`PutCounter` / `DropCounter`,
  `SyncMessage::FullSyncCounters`): the higher `epoch` wins, then the state
  further along (`counters::supersedes`), and a dropped counter keeps its
  state key as a record of the drop, so that an older record replayed from
  a log does not declare it again. That is why these operations are not in
  `in_full_sync`.
- **The date a number is rendered with never goes back**
  (`CounterDef::take`): a clock stepping back must not give a closed
  period's numbers again. With a reset, the prefix and suffix must name the
  period (`CounterDef::check`).
- The unique index a counter stands on cannot be dropped while it is
  declared, and a collection with a counter cannot be sharded.
- `solidb-dump` writes `counter` records with their state; `solidb-restore`
  takes the same counter off the target, loads the documents with their
  numbers and declares it afterwards.
