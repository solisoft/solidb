# SoliDB Backup & Restore Tools

SoliDB provides two command-line utilities for backing up and restoring your data:

- **`solidb-dump`** - Export databases and collections to JSON
- **`solidb-restore`** - Import data from JSON dumps

## Building the Tools

```bash
cargo build --release --bin solidb-dump --bin solidb-restore
```

The compiled binaries will be in `target/release/`.

---

## solidb-dump

A database dump includes multivector and embedding settings and the indexes on materialized views. Restore builds those indexes after recreating the views. A logical dump captures current columnar rows only. Use a physical backup to preserve columnar tags, branches and historical snapshots.

Export SoliDB databases or collections to JSON format.

### Usage

```bash
solidb-dump [OPTIONS] --database <DATABASE>
solidb-dump [OPTIONS] --all-databases
```

### Options

| Option                      | Short | Description                                               | Default     |
| --------------------------- | ----- | --------------------------------------------------------- | ----------- |
| `--database <DATABASE>`     | `-d`  | Database name. Required unless `--all-databases`.         |             |
| `--all-databases`           |       | Dump every readable database into one stream. Conflicts with `-d` and `-c`. | off |
| `--collection <COLLECTION>` | `-c`  | Collection name (optional, dumps all if not specified)    |             |
| `--output <FILE>`           | `-o`  | Output file (optional, writes to stdout if not specified) |             |
| `--host <HOST>`             | `-H`  | Database host                                             | `localhost` |
| `--port <PORT>`             | `-P`  | Database port                                             | `6745`      |
| `--pretty`                  |       | Pretty-print JSON output                                  |             |

### Examples

**Dump entire database to file:**

```bash
solidb-dump -d mydb -o backup.json --pretty
```

**Dump single collection:**

```bash
solidb-dump -d mydb -c users -o users.json
```

**Dump to stdout (for piping):**

```bash
solidb-dump -d mydb -c users | gzip > users.json.gz
```

**Dump from remote server:**

```bash
solidb-dump -H prod-server.com -P 6745 -d mydb -o production-backup.json
```

**Dump every database at once:**

```bash
solidb-dump --all-databases -o all.jsonl
```

Every record carries its own `_database`, so the combined dump restores to the
right place with no `-d`. The server only lists databases the caller can read,
so this captures exactly those — `_system` included, with its credential
collections (`_env`, `_admins`, `_api_keys`) skipped as they are everywhere
else. Restoring `_system` into a live server collides with the bookkeeping
already there, so pair it with an exclusion unless you want roles and config
back:

```bash
solidb-restore -i all.jsonl --create-database --exclude-collection '_*'
```

### Output Format

The dump file is a JSON object with the following structure:

```json
{
  "database": "mydb",
  "collections": [
    {
      "name": "users",
      "shardConfig": {
        "num_shards": 4,
        "replication_factor": 2,
        "shard_key": "_key"
      },
      "documents": [
        { "_id": "1", "_key": "user1", "name": "Alice" },
        { "_id": "2", "_key": "user2", "name": "Bob" }
      ]
    }
  ]
}
```

**Notes:**

- `shardConfig` is `null` for non-sharded collections
- All document metadata (`_id`, `_key`, `_rev`) is preserved
- Documents are exported in arbitrary order

---

## solidb-restore

Import databases and collections from JSON dumps created by `solidb-dump`.

### Usage

```bash
solidb-restore [OPTIONS] --input <FILE>
```

### Options

| Option                      | Short | Description                                       | Default             |
| --------------------------- | ----- | ------------------------------------------------- | ------------------- |
| `--input <FILE>`            | `-i`  | Input JSON dump file (required)                   |                     |
| `--host <HOST>`             | `-H`  | Target database host                              | `localhost`         |
| `--port <PORT>`             | `-P`  | Target database port                              | `6745`              |
| `--database <DATABASE>`     |       | Override database name                            | Uses name from dump |
| `--collection <COLLECTION>` |       | Override collection name (single collection only) | Uses name from dump |
| `--exclude-collection <PATTERN>` |  | Skip these collections. Repeatable, comma-separated values accepted, `*` matches any run of characters. | |
| `--create-database`         |       | Create database if it doesn't exist               |                     |
| `--drop`                    |       | Drop existing collection before restore           |                     |

### Examples

**Restore from backup:**

```bash
solidb-restore -i backup.json --create-database
```

**Restore everything except some collections:**

```bash
solidb-restore -i backup.jsonl --exclude-collection audit_log,sessions
solidb-restore -i backup.jsonl --exclude-collection 'events_*'
```

The pattern is matched against the collection name *in the dump*, so it still
selects the right records when `--collection` is rewriting the target. Quote
patterns containing `*` so the shell does not expand them first. Every record
type is filtered — documents, the collection and index declarations, columnar
rows and blob chunks — so an excluded collection is not created at all.
Excluded records are counted and named in the summary and do not affect the
exit status; a pattern that matches nothing warns rather than passing
silently.

**Restore to different database:**

```bash
solidb-restore -i backup.json --database newdb --create-database
```

**Restore and replace existing collection:**

```bash
solidb-restore -i users.json --drop
```

**Restore single collection with new name:**

```bash
solidb-restore -i users.json --collection users_copy
```

**Restore to different server:**

```bash
solidb-restore -i backup.json -H staging.local -P 6745 --create-database
```

### Behavior

- **Database Creation**: Use `--create-database` to automatically create the target database if it doesn't exist
- **Collection Creation**: Collections are created automatically during restore
- **Shard Configuration**: Sharding settings are preserved from the dump
- **Existing Data**:
  - Without `--drop`: Attempts to insert documents (may fail on duplicate keys)
  - With `--drop`: Deletes existing collection first, then recreates

### Error Handling

- Failed document insertions are counted and reported
- First 5 errors are logged to stderr
- A failed restore can leave successfully imported items in place.
- Restore exits nonzero for failed items or for unroutable records skipped without `--allow-skipped`.

---

## Common Workflows

### 1. Regular Backup

```bash
# Daily backup script
DATE=$(date +%Y%m%d)
solidb-dump -d production -o "backups/prod-${DATE}.json" --pretty
```

### 2. Migrate Between Environments

```bash
# Export from production
solidb-dump -H prod.example.com -d mydb -o prod-export.json

# Import to staging
solidb-restore -i prod-export.json -H staging.local -P 6745 --database mydb --create-database --drop
```

### 3. Clone Collection

```bash
# Export collection
solidb-dump -d mydb -c users -o users.json

# Import with new name
solidb-restore -i users.json --collection users_copy
```

### 4. Migrate from Non-Sharded to Sharded

```bash
# 1. Dump existing non-sharded collection
solidb-dump -d mydb -c users -o users.json

# 2. Delete old collection via API or UI

# 3. Create new sharded collection via API or UI
curl -X POST http://localhost:6745/database/mydb/collection \
  -H "Content-Type: application/json" \
  -d '{
    "name": "users",
    "numShards": 8,
    "replicationFactor": 3,
    "shardKey": "_key"
  }'

# 4. Restore data to new sharded collection
solidb-restore -i users.json
```

### 5. Selective Restore

```bash
# Dump all collections
solidb-dump -d mydb -o full-backup.json

# Edit JSON to keep only specific collections
# Then restore
solidb-restore -i filtered-backup.json --database mydb_filtered --create-database
```

### 6. Cross-Version Migration

```bash
# Export from old version
solidb-dump -H old-server -d mydb -o migration.json

# Upgrade server software

# Import to new version
solidb-restore -i migration.json --create-database
```

---

## Performance Tips

1. **Use `--pretty` only when needed** - Pretty-printing increases file size significantly
2. **Compress large dumps** - Use gzip or similar:
   ```bash
   solidb-dump -d mydb | gzip > backup.json.gz
   gunzip -c backup.json.gz | solidb-restore -i -
   ```
3. **Batch size** - Currently fixed at 10,000 documents per query
4. **Network latency** - For large datasets, run tools on same network as database

---

## Limitations

- **No incremental backups** - Always full dumps
- **No schema export** - Index definitions are not included (only data)
- **Single-threaded** - No parallel dump/restore
- **Memory usage** - Large collections may require significant RAM
- **No encryption** - Dump files are plain JSON

---

## Troubleshooting

**"Failed to list collections"**

- Verify database name is correct
- Check server is running and accessible
- Verify permissions/authentication if enabled

**"Collection not found"**

- Database or collection doesn't exist
- Check spelling and case-sensitivity

**"Failed to insert document"**

- Duplicate key conflicts (use `--drop` flag)
- Schema validation errors
- Disk space issues

**Large restore takes too long**

- Normal for large datasets (inserts are sequential)
- Consider splitting dump into multiple files
- Future versions may support parallel restore

---

## Security Considerations

1. **Dump files contain sensitive data** - Secure storage required
2. **No authentication in tools** - Relies on server-level auth
3. **Plain JSON format** - Encrypt dump files if needed:
   ```bash
   solidb-dump -d mydb | gpg --encrypt > backup.json.gpg
   gpg --decrypt backup.json.gpg | solidb-restore -i -
   ```

---

## See Also

- [Sharding Documentation](./SHARDING.md)
- [API Reference](./API.md)
- [SDBQL Query Language](./SDBQL.md)

## Upgrading from 1.x to 2.0

2.0 moves every collection from its own RocksDB column family into one shared
column family (see `storage-format.md`). The move happens automatically at the
first start of 2.0 and is **one-way**: a 1.x binary cannot open the data
directory afterwards.

1. **Take a checkpoint** while still on 1.x:
   `curl -X POST -u admin:… localhost:6745/_api/backup -d '{"path":"pre-2.0"}'`,
   then copy it off the volume. Rolling back = restoring this checkpoint.
2. **Check free disk**: at least 1.2 × your largest collection + 1 GiB. The
   migration copies one collection at a time and frees the old files right
   after, so it never needs twice the whole data set.
3. **Migrate** — either start 2.0 normally (it migrates before binding its
   port; progress is logged every 5 s), or run it offline first:
   `solidb --data-dir ./data --migrate-only`. Raise a Kubernetes
   `startupProbe` accordingly if you migrate on a normal start.
4. **Read the report**: the last log line says how many collections were
   migrated, skipped and failed. A failed one keeps working from its own column
   family and is retried at the next start.

The old column families are dropped in the background after the server has
started; `solidb_column_families` on `/metrics` shows them draining.

## Safe dump replacement

Use `solidb-dump -o latest.jsonl` to preserve the last successful file on export errors. The directory must be writable and have room for both files until the rename. The new file has its own permissions. Do not redirect stdout over your only backup. Shell redirection can truncate it before the tool starts.

## Collection definitions in backups

A schema, field rule, foreign key or counter request that fails during export can leave a restored collection without validation or allocation state. Treat a nonzero exit as a failed backup even if stdout contains records. Optional definition routes returning HTTP 404 are treated as unsupported. Avoid dropping collections during a dump.

## Incomplete cursor pages

Only a Boolean `has_more` set to false ends a cursor successfully. When true, `id` must identify the next batch. A count is an estimate and cannot certify a complete dump. Fewer documents or rows than the count read at the start fail the dump; more, in a collection written to meanwhile, do not. Retry the export after checking server and proxy responses.

## Backup catalog checks

Check that the server returns a list of database names for `--all-databases` and a `collections` array with named entries for columnar data. A successful response with a missing list or unnamed entry invalidates the dump. A server without the columnar endpoint can still return HTTP 404.
