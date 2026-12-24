//! `/sql`: each SQL form returns the rows PostgreSQL would, on documents.
//! The text of the translations is checked in crates/solidb-sql.

use serde_json::{json, Value};

use crate::cov_harness::{post, App, Row};

const SQL: &str = "/_api/database/s/sql";

/// The query answers exactly `rows`.
fn rows(query: &str, rows: Value) -> Row {
    post(
        SQL,
        json!({ "query": query }),
        200,
        &format!(r#""result":{rows}"#),
    )
}

/// The query is refused with a message holding `needle`.
fn refused(query: &str, needle: &str) -> Row {
    post(SQL, json!({ "query": query }), 400, needle)
}

async fn people() -> App {
    let app = App::new();
    app.db("s", &["users", "orders", "items", "archive"]).await;
    app.insert(
        "s",
        "users",
        &[
            json!({"_key": "1", "name": "Alice", "age": 30, "city": "Paris", "email": "a@x.io", "address": {"city": "Paris"}}),
            json!({"_key": "2", "name": "Bob", "age": 17, "city": "Lyon", "email": null, "address": {"city": "Lyon"}}),
            json!({"_key": "3", "name": "Carol", "age": null, "city": "Paris", "address": {"city": "Paris"}}),
            json!({"_key": "4", "name": "Dan", "age": 45, "city": "Nice"}),
        ],
    )
    .await;
    app.insert(
        "s",
        "orders",
        &[
            json!({"_key": "o1", "user_id": "1", "total": 100, "status": "paid"}),
            json!({"_key": "o2", "user_id": "1", "total": 50, "status": "open"}),
            json!({"_key": "o3", "user_id": "2", "total": 20, "status": null}),
        ],
    )
    .await;
    app
}

#[tokio::test(flavor = "multi_thread")]
async fn where_and_null_comparisons() {
    let app = people().await;
    app.assert_rows(vec![
        // Parentheses keep their meaning.
        rows(
            "SELECT name FROM users WHERE city = 'Paris' AND (age > 20 OR age IS NULL) ORDER BY name",
            json!([{"name": "Alice"}, {"name": "Carol"}]),
        ),
        // A comparison with null is not true: Carol has no age.
        rows("SELECT name FROM users WHERE age < 18", json!([{"name": "Bob"}])),
        rows("SELECT name FROM users WHERE NOT (age >= 18)", json!([{"name": "Bob"}])),
        rows(
            "SELECT name FROM users WHERE age <> 30 ORDER BY name",
            json!([{"name": "Bob"}, {"name": "Dan"}]),
        ),
        rows(
            "SELECT name FROM users WHERE city NOT IN ('Paris') ORDER BY name",
            json!([{"name": "Bob"}, {"name": "Dan"}]),
        ),
        rows("SELECT name FROM users WHERE age BETWEEN 18 AND 40", json!([{"name": "Alice"}])),
        rows(
            "SELECT name FROM users WHERE name ILIKE 'a%' OR name LIKE '_ob' ORDER BY name",
            json!([{"name": "Alice"}, {"name": "Bob"}]),
        ),
        rows(
            "SELECT name FROM users WHERE name ~ '^[AB]' ORDER BY name",
            json!([{"name": "Alice"}, {"name": "Bob"}]),
        ),
        rows(
            "SELECT name FROM users WHERE city IS DISTINCT FROM 'Paris' ORDER BY name",
            json!([{"name": "Bob"}, {"name": "Dan"}]),
        ),
        rows(
            "SELECT name FROM users WHERE address.city = 'Lyon'",
            json!([{"name": "Bob"}]),
        ),
        // Parameters by position, number and name.
        post(
            SQL,
            json!({"query": "SELECT name FROM users WHERE age > ? AND city = $2", "bind_vars": [20, "Nice"]}),
            200,
            r#""result":[{"name":"Dan"}]"#,
        ),
        post(
            SQL,
            json!({"query": "SELECT name FROM users WHERE city = :c AND age >= @min", "bind_vars": {"c": "Paris", "min": 1}}),
            200,
            r#""result":[{"name":"Alice"}]"#,
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn aggregates_and_groups() {
    let app = people().await;
    app.assert_rows(vec![
        rows("SELECT COUNT(*) FROM users", json!([{"count": 4}])),
        // COUNT(col) leaves nulls out; SUM of nothing is null.
        rows(
            "SELECT COUNT(*) AS n, COUNT(age) AS na, SUM(age) AS s, MIN(age) AS lo, MAX(age) AS hi FROM users",
            json!([{"hi": 45, "lo": 17, "n": 4, "na": 3, "s": 92}]),
        ),
        rows(
            "SELECT SUM(total) AS s FROM orders WHERE total > 1000",
            json!([{"s": null}]),
        ),
        rows("SELECT COUNT(DISTINCT city) AS n FROM users", json!([{"n": 3}])),
        rows(
            "SELECT city, COUNT(*) AS n FROM users GROUP BY city HAVING n > 1",
            json!([{"city": "Paris", "n": 2}]),
        ),
        rows(
            "SELECT city AS c, COUNT(*) FROM users GROUP BY c ORDER BY 2 DESC, c",
            json!([{"c": "Paris", "count": 2}, {"c": "Lyon", "count": 1}, {"c": "Nice", "count": 1}]),
        ),
        rows(
            "SELECT city, COUNT(*) FILTER (WHERE age > 18) AS adults FROM users GROUP BY city ORDER BY city",
            json!([{"adults": 0, "city": "Lyon"}, {"adults": 1, "city": "Nice"}, {"adults": 1, "city": "Paris"}]),
        ),
        rows(
            "SELECT STRING_AGG(name, ', ' ORDER BY name) AS names FROM users",
            json!([{"names": "Alice, Bob, Carol, Dan"}]),
        ),
        refused(
            "SELECT city, name FROM users GROUP BY city",
            "column `name` must be in GROUP BY or inside an aggregate function",
        ),
        refused("SELECT name FROM users WHERE COUNT(*) > 1", "HAVING"),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn distinct_on_and_grouping_sets() {
    let app = people().await;
    app.assert_rows(vec![
        // The first row of each city, in the ORDER BY order.
        rows(
            "SELECT DISTINCT ON (city) city, name FROM users ORDER BY city, name DESC",
            json!([
                {"city": "Lyon", "name": "Bob"}, {"city": "Nice", "name": "Dan"},
                {"city": "Paris", "name": "Carol"}
            ]),
        ),
        // ROLLUP: one row per user, then the total, its key null.
        rows(
            "SELECT user_id, SUM(total) AS t FROM orders GROUP BY ROLLUP (user_id) ORDER BY t",
            json!([
                {"user_id": "2", "t": 20}, {"user_id": "1", "t": 150}, {"user_id": null, "t": 170}
            ]),
        ),
        rows(
            "SELECT user_id, SUM(total) AS t FROM orders GROUP BY user_id WITH ROLLUP ORDER BY t",
            json!([
                {"user_id": "2", "t": 20}, {"user_id": "1", "t": 150}, {"user_id": null, "t": 170}
            ]),
        ),
        rows(
            "SELECT city, COUNT(*) AS n FROM users GROUP BY GROUPING SETS ((city), ()) ORDER BY n DESC, city",
            json!([
                {"city": null, "n": 4}, {"city": "Paris", "n": 2},
                {"city": "Lyon", "n": 1}, {"city": "Nice", "n": 1}
            ]),
        ),
        // GROUPING(k) is 1 on the rows where k is left out.
        rows(
            "SELECT user_id, GROUPING(user_id) AS g FROM orders GROUP BY ROLLUP (user_id) ORDER BY g, user_id",
            json!([
                {"user_id": "1", "g": 0}, {"user_id": "2", "g": 0}, {"user_id": null, "g": 1}
            ]),
        ),
        // CUBE (a, b): (a, b), (a), (b), ().
        rows(
            "SELECT COUNT(*) AS n FROM orders GROUP BY CUBE (user_id, status) HAVING COUNT(*) > 1 ORDER BY n",
            json!([{"n": 2}, {"n": 3}]),
        ),
        // Over no row, ROLLUP, CUBE and the empty set are the grand total alone.
        rows(
            "SELECT user_id, COUNT(*) AS n, SUM(total) AS t FROM orders WHERE total > 1000 GROUP BY ROLLUP (user_id)",
            json!([{"user_id": null, "n": 0, "t": null}]),
        ),
        rows(
            "SELECT COUNT(*) AS n FROM orders WHERE total > 1000 GROUP BY CUBE (user_id, status)",
            json!([{"n": 0}]),
        ),
        rows(
            "SELECT city, COUNT(*) AS n FROM users WHERE city = 'Rome' GROUP BY GROUPING SETS ((city), ())",
            json!([{"city": null, "n": 0}]),
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn joins_and_subqueries() {
    let app = people().await;
    app.assert_rows(vec![
        // A subquery without FROM is one row, not an expression in
        // parentheses.
        rows(
            "SELECT (SELECT 1) AS a, x.b FROM (SELECT 2 AS b) x WHERE EXISTS (SELECT 1)",
            json!([{"a": 1, "b": 2}]),
        ),
        // LEFT JOIN keeps the users without an order.
        rows(
            "SELECT u.name, o.total FROM users u LEFT JOIN orders o ON o.user_id = u._key ORDER BY u.name, o.total",
            json!([
                {"name": "Alice", "total": 50}, {"name": "Alice", "total": 100},
                {"name": "Bob", "total": 20}, {"name": "Carol", "total": null}, {"name": "Dan", "total": null}
            ]),
        ),
        rows(
            "SELECT u.name, o.total FROM orders o RIGHT JOIN users u ON o.user_id = u._key WHERE o.total IS NULL ORDER BY u.name",
            json!([{"name": "Carol", "total": null}, {"name": "Dan", "total": null}]),
        ),
        // Tables without an alias are qualified by their name.
        rows(
            "SELECT users.name, orders.total FROM users JOIN orders ON orders.user_id = users._key ORDER BY total DESC",
            json!([{"name": "Alice", "total": 100}, {"name": "Alice", "total": 50}, {"name": "Bob", "total": 20}]),
        ),
        rows(
            "SELECT u.name, COUNT(o._key) AS n, COALESCE(SUM(o.total), 0) AS spent FROM users u LEFT JOIN orders o ON o.user_id = u._key GROUP BY u.name ORDER BY spent DESC, u.name",
            json!([
                {"n": 2, "name": "Alice", "spent": 150}, {"n": 1, "name": "Bob", "spent": 20},
                {"n": 0, "name": "Carol", "spent": 0}, {"n": 0, "name": "Dan", "spent": 0}
            ]),
        ),
        rows(
            "SELECT name FROM users WHERE _key IN (SELECT user_id FROM orders) ORDER BY name",
            json!([{"name": "Alice"}, {"name": "Bob"}]),
        ),
        rows(
            "SELECT name FROM users u WHERE NOT EXISTS (SELECT 1 FROM orders o WHERE o.user_id = u._key) ORDER BY name",
            json!([{"name": "Carol"}, {"name": "Dan"}]),
        ),
        rows(
            "SELECT name, (SELECT COUNT(*) FROM orders o WHERE o.user_id = u._key) AS n FROM users u ORDER BY name",
            json!([{"n": 2, "name": "Alice"}, {"n": 1, "name": "Bob"}, {"n": 0, "name": "Carol"}, {"n": 0, "name": "Dan"}]),
        ),
        rows(
            "SELECT name FROM users WHERE age > (SELECT AVG(age) FROM users)",
            json!([{"name": "Dan"}]),
        ),
        rows(
            "SELECT * FROM (SELECT name, age FROM users WHERE age IS NOT NULL) AS x WHERE x.age > 20 ORDER BY x.age",
            json!([{"age": 30, "name": "Alice"}, {"age": 45, "name": "Dan"}]),
        ),
        refused(
            "SELECT name FROM users u JOIN orders o ON o.user_id = u._key WHERE total > 60",
            "u.total or o.total",
        ),
        // FULL JOIN: the pairs, the users without a paid order, the
        // orders without a user.
        rows(
            "SELECT u.name, o._key AS k FROM users u FULL JOIN orders o ON o.user_id = u._key AND o.status = 'paid' ORDER BY COALESCE(u.name, ''), k",
            json!([
                {"name": null, "k": "o2"}, {"name": null, "k": "o3"}, {"name": "Alice", "k": "o1"},
                {"name": "Bob", "k": null}, {"name": "Carol", "k": null}, {"name": "Dan", "k": null}
            ]),
        ),
        // A RIGHT JOIN after another join keeps every row of its table.
        rows(
            "SELECT v.name, o._key AS k FROM orders o JOIN users u ON u._key = o.user_id AND u.age > 18 RIGHT JOIN users v ON v._key = u._key ORDER BY v.name, k",
            json!([
                {"name": "Alice", "k": "o1"}, {"name": "Alice", "k": "o2"},
                {"name": "Bob", "k": null}, {"name": "Carol", "k": null}, {"name": "Dan", "k": null}
            ]),
        ),
        refused(
            "DELETE FROM orders USING users u RIGHT JOIN items i ON i.x = u._key WHERE orders.user_id = u._key",
            "RIGHT and FULL JOIN",
        ),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn composed_queries() {
    let app = people().await;
    app.assert_rows(vec![
        rows(
            "SELECT DISTINCT city FROM users ORDER BY city LIMIT 2",
            json!([{"city": "Lyon"}, {"city": "Nice"}]),
        ),
        rows(
            "SELECT city FROM users UNION SELECT status FROM orders WHERE status IS NOT NULL ORDER BY 1",
            json!([{"city": "Lyon"}, {"city": "Nice"}, {"city": "Paris"}, {"city": "open"}, {"city": "paid"}]),
        ),
        rows(
            "SELECT city FROM users EXCEPT SELECT 'Paris' ORDER BY city",
            json!([{"city": "Lyon"}, {"city": "Nice"}]),
        ),
        rows(
            "WITH t AS (SELECT user_id, SUM(total) AS s FROM orders GROUP BY user_id) SELECT u.name, t.s FROM users u JOIN t ON t.user_id = u._key ORDER BY t.s DESC",
            json!([{"name": "Alice", "s": 150}, {"name": "Bob", "s": 20}]),
        ),
        rows(
            "SELECT name, ROW_NUMBER() OVER (ORDER BY age DESC NULLS LAST) AS rn FROM users ORDER BY rn",
            json!([{"name": "Dan", "rn": 1}, {"name": "Alice", "rn": 2}, {"name": "Bob", "rn": 3}, {"name": "Carol", "rn": 4}]),
        ),
        rows(
            "SELECT name FROM users ORDER BY age DESC NULLS FIRST LIMIT 2",
            json!([{"name": "Carol"}, {"name": "Dan"}]),
        ),
        rows(
            "SELECT name FROM users ORDER BY name OFFSET 2",
            json!([{"name": "Carol"}, {"name": "Dan"}]),
        ),
        rows(
            "SELECT name FROM users ORDER BY name FETCH FIRST 1 ROWS ONLY",
            json!([{"name": "Alice"}]),
        ),
        rows(
            "VALUES (1, 'a'), (2, 'b')",
            json!([{"column1": 1, "column2": "a"}, {"column1": 2, "column2": "b"}]),
        ),
        rows(
            "SELECT 1 + 1 AS two, 'a' || 'b' AS ab, LENGTH('héllo') AS l, SUBSTRING('hello', 2, 3) AS sub, POSITION('l' IN 'hello') AS pos, CAST('42' AS INTEGER) AS i",
            json!([{"ab": "ab", "i": 42, "l": 5, "pos": 3, "sub": "ell", "two": 2}]),
        ),
        rows(
            "SELECT name, CASE WHEN age >= 18 THEN 'adult' WHEN age < 18 THEN 'minor' ELSE '?' END AS kind FROM users ORDER BY name",
            json!([{"kind": "adult", "name": "Alice"}, {"kind": "minor", "name": "Bob"}, {"kind": "?", "name": "Carol"}, {"kind": "adult", "name": "Dan"}]),
        ),
        rows(
            "SELECT name, age + 1 AS next FROM users WHERE city = 'Paris' ORDER BY name",
            json!([{"name": "Alice", "next": 31}, {"name": "Carol", "next": null}]),
        ),
        refused("DROP TABLE users", "only SELECT, INSERT, UPDATE, DELETE and EXPLAIN"),
        refused("SELECT 1; SELECT 2", "one statement at a time"),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_and_returning() {
    let app = people().await;
    app.assert_rows(vec![
        rows(
            "INSERT INTO items (_key, name, qty, meta.color) VALUES ('i1', 'pen', 3, 'red'), ('i2', 'cup', 1, 'blue') RETURNING _key, meta",
            json!([{"_key": "i1", "meta": {"color": "red"}}, {"_key": "i2", "meta": {"color": "blue"}}]),
        ),
        // A nested column is merged into its object, not replacing it.
        rows(
            "UPDATE items SET qty = qty + 10, meta.size = 'L' WHERE _key = 'i1' RETURNING qty, meta",
            json!([{"meta": {"color": "red", "size": "L"}, "qty": 13}]),
        ),
        rows(
            "INSERT INTO items (_key, qty) VALUES ('i2', 5), ('i9', 7) ON CONFLICT (_key) DO UPDATE SET qty = items.qty + EXCLUDED.qty RETURNING _key, qty",
            json!([{"_key": "i2", "qty": 6}, {"_key": "i9", "qty": 7}]),
        ),
        // DO NOTHING returns the rows inserted, and only them.
        rows(
            "INSERT INTO items (_key, qty) VALUES ('i2', 99), ('i5', 5) ON CONFLICT (_key) DO NOTHING RETURNING _key, qty",
            json!([{"_key": "i5", "qty": 5}]),
        ),
        rows(
            "INSERT INTO archive (n, q) SELECT name, qty FROM items WHERE name IS NOT NULL ORDER BY name RETURNING n, q",
            json!([{"n": "cup", "q": 6}, {"n": "pen", "q": 13}]),
        ),
        rows(
            "UPDATE items i SET qty = 0 FROM archive a WHERE a.n = i.name AND a.q > 10 RETURNING i._key, i.qty",
            json!([{"_key": "i1", "qty": 0}]),
        ),
        rows(
            "DELETE FROM items WHERE qty < 6 RETURNING _key",
            json!([{"_key": "i1"}, {"_key": "i5"}]),
        ),
        rows(
            "SELECT _key, qty FROM items ORDER BY _key",
            json!([{"_key": "i2", "qty": 6}, {"_key": "i9", "qty": 7}]),
        ),
        refused("INSERT INTO items VALUES (1)", "needs the column list"),
        refused("UPDATE items SET _key = 'x'", "set by the server"),
    ])
    .await;
}

#[tokio::test]
async fn translation_and_dry_run_reject_excessive_generated_nesting() {
    let app = App::new();
    app.db("s", &[]).await;
    let sql = format!("SELECT 1{} AS result", " ~ 1".repeat(70));
    let message = "SQL parse error: translated expression exceeds the SDBQL nesting limit";
    app.assert_rows(vec![
        post("/_api/sql/translate", json!({"query":sql}), 400, message),
        post(SQL, json!({"query":sql, "dry_run":true}), 400, message),
        refused(&sql, message),
        rows("SELECT 1 AS result", json!([{"result":1}])),
    ])
    .await;
}

/// `/sql` under a transaction, by a viewer, and with parameters it cannot
/// read.
#[tokio::test(flavor = "multi_thread")]
async fn sql_in_a_transaction_and_what_is_refused() {
    let app = people().await;
    let (_, begun) = app
        .json("POST", "/_api/database/s/transaction/begin", json!({}))
        .await;
    let tx = begun["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{begun}"))
        .to_string();
    let insert = json!({"query": "INSERT INTO items (_key, n) VALUES ('t1', 1)"});
    let read = "SELECT n FROM items WHERE _key = 't1'";
    let viewer = app.user("sql_viewer", &["viewer"]);
    app.assert_rows(vec![
        post(SQL, insert, 200, "").h("X-Transaction-ID", &tx),
        // Seen by its transaction, by nobody else before the commit.
        post(SQL, json!({ "query": read }), 200, r#""result":[{"n":1}]"#)
            .h("X-Transaction-ID", &tx),
        rows(read, json!([])),
        post(
            &format!("/_api/database/s/transaction/{tx}/commit"),
            json!({}),
            200,
            "",
        ),
        rows(read, json!([{"n": 1}])),
        // The transaction is over.
        post(SQL, json!({ "query": read }), 404, "error").h("X-Transaction-ID", &tx),
        post(SQL, json!({ "query": read }), 400, "error").h("X-Transaction-ID", "nope"),
        // A viewer reads, and writes nothing.
        rows(read, json!([{"n": 1}])).by_user(&viewer),
        post(SQL, json!({"query": "DELETE FROM items"}), 403, "error").by_user(&viewer),
        rows(read, json!([{"n": 1}])),
        post(
            SQL,
            json!({"query": read, "bind_vars": "x"}),
            400,
            "bind_vars must be an object or an array",
        ),
        post(
            SQL,
            json!({"query": "SELECT NO_SUCH_FUNCTION(1) AS x"}),
            500,
            "Query execution error",
        ),
    ])
    .await;
}
