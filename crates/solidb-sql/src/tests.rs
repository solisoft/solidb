//! Translations: the SDBQL text each SQL form becomes. The rows they
//! return are checked against a server in tests/http_api/sql_tests.rs.

use crate::translate_sql_to_sdbql as t;

fn ok(sql: &str) -> String {
    match t(sql) {
        Ok(s) => s,
        Err(e) => panic!("{sql}\n  -> {e}"),
    }
}

fn fails(sql: &str, needle: &str) {
    match t(sql) {
        Ok(s) => panic!("{sql}\n  translated to\n{s}"),
        Err(e) => assert!(
            e.to_string().contains(needle),
            "{sql}\n  error: {e}\n  expected: {needle}"
        ),
    }
}

#[test]
fn smoke() {
    for sql in [
        "SELECT * FROM users",
        "SELECT name, age FROM users WHERE age > 18 AND (city = 'Paris' OR age IS NULL) ORDER BY name DESC LIMIT 10 OFFSET 5",
        "SELECT COUNT(*) FROM users",
        "SELECT city, COUNT(*) AS n, AVG(age) FROM users GROUP BY city HAVING COUNT(*) > 1 ORDER BY n DESC",
        "SELECT u.name, o.total FROM users u LEFT JOIN orders o ON o.user_id = u._key",
        "SELECT * FROM users INNER JOIN orders ON orders.user_id = users._key",
        "SELECT name FROM users WHERE _key IN (SELECT user_id FROM orders)",
        "SELECT name FROM users u WHERE EXISTS (SELECT 1 FROM orders o WHERE o.user_id = u._key)",
        "SELECT 1 + 1",
        "SELECT DISTINCT city FROM users ORDER BY city LIMIT 2",
        "SELECT city FROM users UNION SELECT status FROM orders ORDER BY 1",
        "WITH p AS (SELECT * FROM users WHERE city = 'Paris') SELECT name FROM p",
        "SELECT name, ROW_NUMBER() OVER (PARTITION BY city ORDER BY age DESC NULLS LAST) AS rn FROM users ORDER BY rn",
        "SELECT CASE WHEN age >= 18 THEN 'adult' ELSE 'minor' END AS kind, CAST(age AS TEXT), name || '!' FROM users",
        "SELECT name FROM users WHERE age > ? AND city = $2 AND name LIKE :pattern",
        "INSERT INTO users (name, age, address.city) VALUES ('Ann', 30, 'Lyon'), ('Bob', 20, 'Nice') RETURNING _key, name",
        "INSERT INTO users (_key, visits) VALUES ('a', 1) ON CONFLICT (_key) DO UPDATE SET visits = users.visits + EXCLUDED.visits",
        "UPDATE users SET age = age + 1, address.city = 'Paris' WHERE name = 'Ann' RETURNING *",
        "DELETE FROM users WHERE age < 18 RETURNING name",
        "EXPLAIN SELECT * FROM users WHERE age > 1",
    ] {
        let s = ok(sql);
        println!("{sql}\n{s}\n");
    }
}

#[test]
fn refusals() {
    fails(
        "SELECT a FROM t; SELECT b FROM t",
        "one statement at a time",
    );
    fails("CREATE TABLE t (a INT)", "only SELECT");
    fails(
        "SELECT name FROM users u JOIN orders o ON o.u = u._key WHERE total > 1",
        "ambiguous",
    );
    fails(
        "SELECT city, name FROM users GROUP BY city",
        "must be in GROUP BY",
    );
    fails("SELECT name FROM users WHERE COUNT(*) > 1", "WHERE");
    fails("INSERT INTO t VALUES (1, 2)", "column list");
}

fn has(sql: &str, needles: &[&str]) {
    let s = ok(sql);
    for n in needles {
        assert!(s.contains(n), "{sql}\n  translated to\n{s}\n  without: {n}");
    }
}

#[test]
fn where_keeps_parentheses() {
    has(
        "SELECT * FROM items WHERE a = 1 AND (b = 2 OR c IS NULL)",
        &["AND ((i.b == 2) OR (i.c == null))"],
    );
}

#[test]
fn comparisons_leave_nulls_out() {
    has(
        "SELECT * FROM items WHERE a < 18",
        &["i.a != null AND i.a < 18"],
    );
    has(
        "SELECT * FROM items WHERE a <> 1",
        &["i.a != null AND i.a != 1"],
    );
    has(
        "SELECT * FROM items WHERE NOT (a >= 18)",
        &["i.a != null AND i.a < 18"],
    );
}

#[test]
fn aggregates_without_group_by() {
    has(
        "SELECT COUNT(*) FROM items",
        &["COLLECT AGGREGATE _a1 = COUNT()", "count: _a1"],
    );
    has("SELECT COUNT(a) FROM items", &["COUNT(i.a)"]);
    has("SELECT SUM(a) AS s FROM items", &["== 0 ? null :"]);
}

#[test]
fn left_join_keeps_rows_without_a_match() {
    has(
        "SELECT a.x, b.y FROM a LEFT JOIN b ON b.k = a.k",
        &[
            "FOR a2 IN a",
            "LET _m1 = (FOR b2 IN b FILTER",
            "FOR b2 IN (LENGTH(_m1) > 0 ? _m1 : [null])",
        ],
    );
}

#[test]
fn an_unaliased_table_is_read_by_its_own_name() {
    has(
        "SELECT users.name FROM users JOIN orders ON orders.uid = users._key",
        &[
            "FOR u IN users",
            "FOR o IN orders",
            "o.uid == u._key",
            "name: u.name",
        ],
    );
}

#[test]
fn parameters() {
    has("SELECT * FROM items WHERE a = ? AND b = ?", &["@p1", "@p2"]);
    has("SELECT * FROM items WHERE a = $2", &["@p2"]);
    has(
        "SELECT * FROM items WHERE a = :name AND b = @other",
        &["@name", "@other"],
    );
}

#[test]
fn writes_return_what_they_wrote() {
    has(
        "INSERT INTO items (a) VALUES (1)",
        &["INSERT { a: 1 } INTO items", "RETURN NEW"],
    );
    has(
        "DELETE FROM items WHERE a = 1",
        &["REMOVE i IN items", "RETURN OLD"],
    );
    has("UPDATE items SET a.b = 1", &["MERGE(i.a, { b: 1 })"]);
}

#[test]
fn more_refusals() {
    fails("SELECT * FROM a NATURAL JOIN b", "NATURAL JOIN");
    fails("SELECT * FROM s.t", "without a schema");
    fails("UPDATE t SET _key = 'x'", "set by the server");
    fails("INSERT INTO t (a) VALUES (1, 2)", "2 values for 1 columns");
    fails(
        "SELECT a FROM items UNION SELECT a, b FROM items",
        "columns",
    );
}

#[test]
fn variables_never_hide_a_collection() {
    // `a` is a collection read later: the first table's variable is not `a`.
    has(
        "SELECT * FROM accounts JOIN a ON a.x = accounts.x",
        &["FOR a2 IN accounts", "FOR a3 IN a"],
    );
    // A CTE keeps its name: it hides the collection in SQL too.
    has(
        "WITH spent AS (SELECT 1 AS x) SELECT x FROM spent",
        &["WITH spent AS", "FOR s IN spent"],
    );
}

#[test]
fn sdbql_aggregates_by_their_name() {
    has(
        "SELECT city, CORR(price, area) AS c, MEDIAN(price) FROM homes GROUP BY city",
        &["CORR(h.price, h.area)", "MEDIAN(h.price)"],
    );
}

#[test]
fn right_and_full_joins_anywhere() {
    for sql in [
        "SELECT u.name, o.total FROM users u FULL JOIN orders o ON o.uid = u._key",
        "SELECT u.name, o.total, p.title FROM users u JOIN orders o ON o.uid = u._key RIGHT JOIN products p ON p._key = o.pid",
        "SELECT * FROM a, b RIGHT JOIN c ON c.x = b.x",
    ] {
        println!("{sql}\n{}\n", ok(sql));
    }
    fails(
        "UPDATE items i SET q = 1 FROM a RIGHT JOIN b ON a.x = b.x WHERE a.k = i.k",
        "RIGHT and FULL JOIN are not translated",
    );
}

#[test]
fn distinct_on_keeps_the_first_row_of_each_key() {
    has(
        "SELECT DISTINCT ON (city) city, name FROM users ORDER BY city, age DESC",
        &[
            "QUALIFY ROW_NUMBER() OVER (PARTITION BY u.city ORDER BY u.city ASC, u.age DESC) == 1",
            "SORT u.city ASC, u.age DESC",
        ],
    );
}

#[test]
fn rollup_cube_and_grouping_sets() {
    for sql in [
        "SELECT city, status, SUM(total) AS t FROM orders GROUP BY ROLLUP (city, status) ORDER BY city, status",
        "SELECT city, COUNT(*) FROM orders GROUP BY CUBE (city, status)",
        "SELECT city, status, COUNT(*) AS n FROM orders GROUP BY GROUPING SETS ((city), (status), ())",
        "SELECT city, SUM(total) FROM orders GROUP BY city WITH ROLLUP",
    ] {
        println!("{sql}\n{}\n", ok(sql));
    }
}

#[test]
fn grouping_names_the_keys_a_set_leaves_out() {
    has(
        "SELECT city, status, GROUPING(city, status) AS g FROM orders GROUP BY ROLLUP (city, status)",
        &["COLLECT city = o.city, status = o.status ROLLUP", "g: (GROUPING(city) * 2 + GROUPING(status)) }"],
    );
    has(
        "SELECT city, status, GROUPING(city, status) AS g FROM orders GROUP BY GROUPING SETS ((city, status), (city), ())",
        &["g: 0 }", "g: 1 }", "g: 3 }"],
    );
    fails("SELECT GROUPING(city) FROM orders", "GROUPING(key");
}

/// Fuzz find (sql_translate): `1e5411` reads as infinity, which no SDBQL
/// literal can hold; the translation is refused instead of producing a
/// query the SDBQL parser refuses.
#[test]
fn a_number_too_large_for_a_double_is_refused() {
    fails("SELECT * FROM t WHERE 1e5411", "out of range");
    fails("SELECT -1e400 FROM t", "out of range");
    // An integer past 64 bits: the SDBQL parser refuses it (found by the
    // sql_translate fuzz target on the v3.7.0 release run).
    fails(
        "SELECT * FROM t WHERE a + 333333333333333333333333333333 > 1",
        "out of range",
    );
    assert!(ok("SELECT * FROM t WHERE a > 9223372036854775807").contains("9223372036854775807"));
    assert!(ok("SELECT 1e300 FROM t").contains("1e300"));
}

/// Fuzz find (sql_translate, v3.7.0 release run): `- -7` became `(--7)`,
/// and `--` starts a comment in SDBQL, so the rest of the line was lost.
#[test]
fn a_minus_before_a_negative_number_is_not_a_comment() {
    for sql in [
        "SELECT - -7 FROM t",
        "SELECT a - - -7 FROM t",
        "SELECT -(-a) FROM t",
    ] {
        let sdbql = ok(sql);
        assert!(!sdbql.contains("--"), "{sql} -> {sdbql}");
    }
}

/// Fuzz find (sql_translate, v3.7.0 release run): a field of a number,
/// `33333.x`, read as a decimal point once translated.
#[test]
fn a_field_of_a_number_keeps_its_parentheses() {
    let sdbql = ok("SELECT (33333).x FROM t");
    assert!(sdbql.contains("(33333)."), "{sdbql}");
}

/// Fuzz find (sql_translate, v3.7.0 release run): NULL in, NULL out
/// repeats each operand's text, so a chain of operators doubled the SDBQL
/// at every level (953 bytes of SQL grew past 4 GB). The translation is
/// refused past 1 MiB.
#[test]
fn a_chain_that_doubles_at_every_level_is_refused() {
    let mut e = "a".to_string();
    for i in 0..40 {
        e = format!("({e} + b{i})");
    }
    let started = std::time::Instant::now();
    fails(&format!("SELECT {e} FROM t"), "too complex");
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    // A shallow chain still translates.
    ok("SELECT ((a + b) + c) + d FROM t");
}

#[test]
fn translated_nesting_is_bounded_even_for_flat_sql() {
    // A left-associative chain costs little SQL parser recursion, but
    // produces nested calls and parentheses in the target language.
    let chain = |n| format!("SELECT 1{} AS result", " ~ 1".repeat(n));
    fails(&chain(70), "nesting");
    ok(&chain(5));
    ok(&format!("SELECT '{}' AS text", "([{".repeat(90)));
    let flat = (0..100)
        .map(|i| format!("ABS({i}) AS x{i}"))
        .collect::<Vec<_>>()
        .join(", ");
    ok(&format!("SELECT {flat}"));
}
