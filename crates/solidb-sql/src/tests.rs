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

/// Fuzz finds (sql_translate, nightlies of 2026-12-13 to 12-21): a name SQL
/// accepts and SDBQL reads as several tokens was copied through.
#[test]
fn a_function_name_sdbql_cannot_read_is_refused() {
    for sql in [
        "SELECT F$0$M() FROM t",
        "SELECT wFO@M(a) FROM t",
        "SELECT \"a b\"(1) FROM t",
        "SELECT \"x) RETURN 1 //\"(1) FROM t",
        "SELECT é(1) FROM t",
        "FROM F ,RM\t\t\t\t\toN FRO$0$OM\t(\t\t )\t",
    ] {
        fails(sql, "");
    }
    has("SELECT my_fn2(a) FROM t", &["MY_FN2(t2.a)"]);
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

/// `(RETURN 1)` is not a subquery in SDBQL.
#[test]
fn a_subquery_without_from_reads_one_row() {
    has(
        "SELECT (SELECT 1) FROM t",
        &["LET _q1 = (FOR _one IN [0] RETURN 1)"],
    );
    has(
        "SELECT a FROM t WHERE EXISTS (SELECT 1)",
        &["(FOR _one IN [0] LIMIT 1 RETURN 1)"],
    );
    has(
        "SELECT x.a FROM (SELECT 1 AS a) x",
        &["FOR x IN (FOR _one IN [0] RETURN { a: 1 })"],
    );
}

#[test]
fn text_and_number_functions() {
    for (sql, sdbql) in [
        ("OCTET_LENGTH(a)", "BYTE_LENGTH(t2.a)"),
        ("SUBSTR(a, 2)", "SUBSTRING(t2.a, 1)"),
        ("SUBSTRING(a FROM 2 FOR 3)", "SUBSTRING(t2.a, 1, 3)"),
        ("SUBSTRING(a, n)", "SUBSTRING(t2.a, MAX([0, t2.n - 1]))"),
        ("STRPOS(a, 'x')", "(FIND_FIRST(t2.a, \"x\") + 1)"),
        ("INSTR(a, 'x')", "(FIND_FIRST(t2.a, \"x\") + 1)"),
        ("POSITION('x' IN a)", "(FIND_FIRST(t2.a, \"x\") + 1)"),
        ("LN(a)", "LOG(t2.a)"),
        ("LOG(a)", "LOG10(t2.a)"),
        ("LOG(2, a)", "(LOG(t2.a) / LOG(2))"),
        ("MOD(a, 3)", "(t2.a % 3)"),
        ("POWER(a, 2)", "POW(t2.a, 2)"),
        ("CEILING(a)", "CEIL(t2.a)"),
        ("CEIL(a)", "CEIL(t2.a)"),
        ("FLOOR(a)", "FLOOR(t2.a)"),
        ("RANDOM()", "RANDOM()"),
        ("IFNULL(a, 0)", "COALESCE(t2.a, 0)"),
        ("NVL(a, b)", "COALESCE(t2.a, t2.b)"),
        (
            "CONCAT_WS('-', a, b)",
            "CONCAT_SEPARATOR(\"-\", t2.a, t2.b)",
        ),
        ("LPAD(a, 5)", "PAD_LEFT(t2.a, 5, \" \")"),
        ("RPAD(a, 5, '0')", "PAD_RIGHT(t2.a, 5, \"0\")"),
        ("BTRIM(a)", "TRIM(t2.a)"),
        ("INITCAP(a)", "TITLE_CASE(t2.a)"),
        ("TRIM(a)", "TRIM(t2.a)"),
        ("TRIM(LEADING 'x' FROM a)", "LTRIM(t2.a, \"x\")"),
        ("TRIM(TRAILING 'x' FROM a)", "RTRIM(t2.a, \"x\")"),
        ("TRIM(BOTH 'x' FROM a)", "TRIM(t2.a, \"x\")"),
    ] {
        has(&format!("SELECT {sql} FROM t"), &[sdbql]);
    }
}

#[test]
fn dates_and_intervals() {
    for (sql, sdbql) in [
        ("NOW()", "NOW_ISO()"),
        ("CURRENT_DATE", "LEFT(NOW_ISO(), 10)"),
        ("CURRENT_TIME", "SUBSTRING(NOW_ISO(), 11, 12)"),
        ("DATE_PART('year', d)", "DATE_YEAR(t2.d)"),
        (
            "DATE_TRUNC('month', d)",
            "DATE_TRUNC(t2.d, LOWER(\"month\"))",
        ),
        (
            "DATE_TRUNC('day', d, 'Europe/Paris')",
            "DATE_TRUNC(t2.d, LOWER(\"day\"), \"Europe/Paris\")",
        ),
        ("EXTRACT(YEAR FROM d)", "DATE_YEAR(t2.d)"),
        ("EXTRACT(MONTH FROM d)", "DATE_MONTH(t2.d)"),
        ("EXTRACT(DAY FROM d)", "DATE_DAY(t2.d)"),
        ("EXTRACT(HOUR FROM d)", "DATE_HOUR(t2.d)"),
        ("EXTRACT(MINUTE FROM d)", "DATE_MINUTE(t2.d)"),
        ("EXTRACT(SECOND FROM d)", "DATE_SECOND(t2.d)"),
        ("EXTRACT(MILLISECOND FROM d)", "DATE_MILLISECOND(t2.d)"),
        ("EXTRACT(DOW FROM d)", "DATE_DAYOFWEEK(t2.d)"),
        ("EXTRACT(DOY FROM d)", "DATE_DAYOFYEAR(t2.d)"),
        ("EXTRACT(WEEK FROM d)", "DATE_ISOWEEK(t2.d)"),
        ("EXTRACT(QUARTER FROM d)", "DATE_QUARTER(t2.d)"),
        ("EXTRACT(ISOYEAR FROM d)", "DATE_ISOWEEKYEAR(t2.d)"),
        (
            "EXTRACT(ISODOW FROM d)",
            "(DATE_DAYOFWEEK(t2.d) == 0 ? 7 : DATE_DAYOFWEEK(t2.d))",
        ),
        ("EXTRACT(EPOCH FROM d)", "(DATE_TIMESTAMP(t2.d) / 1000)"),
        ("DATE '2026-01-01'", "\"2026-01-01\""),
        ("d + INTERVAL '2 days'", "DATE_ADD(t2.d, 2, \"day\")"),
        ("d - INTERVAL '3' HOUR", "DATE_SUBTRACT(t2.d, 3, \"hour\")"),
        (
            "d + INTERVAL '5 msec'",
            "DATE_ADD(t2.d, 5, \"millisecond\")",
        ),
    ] {
        has(&format!("SELECT {sql} FROM t"), &[sdbql]);
    }
    fails("SELECT EXTRACT(CENTURY FROM d) FROM t", "EXTRACT(CENTURY");
    fails("SELECT DATE_PART(1 + 1, d) FROM t", "the field is a word");
    fails("SELECT INTERVAL '2 days' FROM t", "only read after + or -");
    fails("SELECT d + INTERVAL '2 fortnights' FROM t", "interval unit");
    fails("SELECT d + INTERVAL 'x days' FROM t", "is not a number");
    fails(
        "SELECT d + INTERVAL '1 day 2 hours' FROM t",
        "one amount and one unit",
    );
    fails("SELECT d + INTERVAL (a) DAY FROM t", "the interval (a)");
}

#[test]
fn casts_accesses_and_operators() {
    for (sql, sdbql) in [
        ("+a", "\"?column?\": t2.a"),
        ("-a", "(-t2.a)"),
        ("NOT b", "(t2.b == false)"),
        ("ARRAY[1, a]", "[1, t2.a]"),
        ("a[1]", "t2.a[0]"),
        ("a['k']", "t2.a[\"k\"]"),
        ("a[n]", "t2.a[t2.n - 1]"),
        ("a -> 'k'", "t2.a[\"k\"]"),
        ("a -> 0", "t2.a[0]"),
        ("a ->> 'k'", "JSON_STRINGIFY(t2.a[\"k\"])"),
        ("NULL", "null"),
        ("CAST(a AS INT)", "ROUND(TO_NUMBER(t2.a))"),
        ("CAST(a AS DOUBLE)", "TO_NUMBER(t2.a)"),
        ("CAST(a AS BOOLEAN)", "TO_BOOL(t2.a)"),
        ("CAST(a AS DATE)", "LEFT(DATE_ISO8601(t2.a), 10)"),
        ("CAST(a AS TIMESTAMP)", "DATE_ISO8601(t2.a)"),
        ("CAST(a AS JSON)", "JSON_PARSE(t2.a)"),
        ("CASE a WHEN 1 THEN 'x' END", "((t2.a == 1) ? \"x\" : null)"),
    ] {
        has(&format!("SELECT {sql} FROM t"), &[sdbql]);
    }
    for (sql, sdbql) in [
        ("a IS TRUE", "t2.a == true"),
        ("a IS NOT TRUE", "t2.a != true"),
        ("a IS FALSE", "t2.a == false"),
        ("a IS NOT FALSE", "t2.a != false"),
        ("NOT (a = 1)", "t2.a != null AND t2.a != 1"),
        ("NOT (a <> 1)", "t2.a == 1"),
        ("NOT (a < 1)", "t2.a >= 1"),
        ("NOT (a >= 1)", "t2.a != null AND t2.a < 1"),
        ("NOT (a > 1)", "t2.a != null AND t2.a <= 1"),
        ("NOT (a <= 1)", "t2.a > 1"),
        ("a ~ '^x'", "REGEX_TEST(t2.a, \"^x\")"),
        ("a ~* 'x'", "REGEX_TEST(t2.a, \"x\", true)"),
        ("a !~ 'y'", "NOT (REGEX_TEST(t2.a, \"y\"))"),
        ("a ILIKE 'x%'", "LIKE(t2.a, \"x%\", true)"),
        ("a NOT LIKE '%x' ESCAPE '\\'", "NOT (t2.a LIKE \"%x\")"),
        ("a = ANY (b)", "t2.a IN t2.b"),
        ("a <> ALL (b)", "t2.a NOT IN t2.b"),
        ("a = ANY (SELECT c FROM u)", "t2.a IN _q1"),
    ] {
        has(&format!("SELECT a FROM t WHERE {sql}"), &[sdbql]);
    }
    fails("SELECT (a, b) FROM t", "outside of an IN list");
    fails("SELECT ~a FROM t", "the operator `~`");
    fails("SELECT CEIL(a TO DAY) FROM t", "CEIL(a TO DAY)");
    fails("SELECT CAST(a AS BYTEA) FROM t", "CAST to BYTEA");
    fails("SELECT a[1.5] FROM t", "not a whole number");
    fails("SELECT a[1:2] FROM t", "the access");
    fails("SELECT X'00' FROM t", "the literal X'00'");
    fails("SELECT a FROM t WHERE a SIMILAR TO 'x'", "SIMILAR TO");
    fails(
        "SELECT a FROM t WHERE a > ANY (b)",
        "they are IN and NOT IN",
    );
    fails(
        "SELECT a FROM t WHERE a LIKE 'x' ESCAPE '!'",
        "ESCAPE takes",
    );
    fails("SELECT a FROM t WHERE a LIKE ANY ('x', 'y')", "LIKE ANY");
    fails("SELECT a FROM t WHERE a IN UNNEST(b)", "IN UNNEST(b)");
}

#[test]
fn aggregates_and_their_options() {
    for (sql, sdbql) in [
        ("STDDEV(a)", "STDDEV_SAMPLE(t2.a)"),
        ("STDDEV_POP(a)", "= STDDEV(t2.a)"),
        ("VARIANCE(a)", "VARIANCE_SAMPLE(t2.a)"),
        ("VAR_POP(a)", "= VARIANCE(t2.a)"),
        (
            "ARRAY_AGG(a ORDER BY b DESC)",
            "ARRAY_AGG(t2.a ORDER BY t2.b DESC)",
        ),
        ("GROUP_CONCAT(DISTINCT a)", "STRING_AGG(t2.a, \",\", true)"),
        ("COUNT(*) FILTER (WHERE a > 1)", "COUNT_IF((t2.a > 1))"),
        (
            "COUNT(a) FILTER (WHERE a > 1)",
            "COUNT_IF(t2.a != null AND (t2.a > 1))",
        ),
        (
            "COUNT(DISTINCT a) FILTER (WHERE a > 1)",
            "COUNT_DISTINCT_IF(t2.a, t2.a != null AND (t2.a > 1))",
        ),
        ("SUM(a) FILTER (WHERE a > 1)", "SUM_IF(t2.a, (t2.a > 1))"),
        ("ARRAY[MAX(b)]", "MAX(t2.b)"),
        ("TRIM(LEADING 'x' FROM MAX(a))", "MAX(t2.a)"),
        ("CASE WHEN MAX(a) > 1 THEN MIN(b) END", "MIN(t2.b)"),
        ("EXTRACT(YEAR FROM MAX(d))", "MAX(t2.d)"),
    ] {
        has(&format!("SELECT g, {sql} FROM t GROUP BY g"), &[sdbql]);
    }
    fails(
        "SELECT OCTET_LENGTH() FROM t",
        "takes 1 argument(s), here 0",
    );
    fails("SELECT MOD(a) FROM t", "takes 2 argument(s), here 1");
    fails("SELECT CONCAT_WS() FROM t", "needs a separator");
    fails(
        "SELECT LOWER(a) FILTER (WHERE a > 1) FROM t",
        "not to LOWER",
    );
    fails("SELECT LOWER(DISTINCT a) FROM t", "are for aggregates");
    fails("SELECT LOWER(*) FROM t", "* goes in COUNT(*)");
    fails("SELECT LOWER(a => 1) FROM t", "the argument `a => 1`");
    fails("SELECT SUM(DISTINCT a) FROM t", "SUM(DISTINCT");
    fails(
        "SELECT ARRAY_AGG(DISTINCT a) FROM t",
        "ARRAY_AGG with DISTINCT",
    );
    fails("SELECT STDDEV(DISTINCT a) FROM t", "FILTER in STDDEV");
    fails(
        "SELECT STRING_AGG(a, ',') FILTER (WHERE a > 1) FROM t",
        "FILTER on STRING_AGG",
    );
    fails("SELECT GROUPING(a) FROM t", "goes with a GROUP BY");
    fails(
        "SELECT PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY a) FROM t",
        "WITHIN GROUP",
    );
}

#[test]
fn window_frames() {
    let over = |w: &str| format!("SELECT {w} FROM t");
    has(
        &over("SUM(b) OVER (PARTITION BY a ORDER BY c ROWS BETWEEN 2 PRECEDING AND 1 FOLLOWING)"),
        &["(PARTITION BY t2.a ORDER BY t2.c ASC ROWS BETWEEN 2 PRECEDING AND 1 FOLLOWING)"],
    );
    has(
        &over("SUM(b) OVER (ORDER BY c RANGE BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING)"),
        &["RANGE BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING"],
    );
    has(
        &over("SUM(b) OVER (ORDER BY c ROWS 3 PRECEDING)"),
        &["ROWS BETWEEN 3 PRECEDING AND CURRENT ROW"],
    );
    has(&over("COUNT(*) OVER ()"), &["COUNT(1) OVER ()"]);
    fails(&over("LOWER(a) OVER ()"), "is not a window function here");
    fails(
        &over("SUM(a) FILTER (WHERE a > 1) OVER ()"),
        "FILTER on the window function",
    );
    fails(&over("SUM(DISTINCT a) OVER ()"), "DISTINCT in the window");
    fails(
        &over("SUM(a) OVER (ORDER BY b GROUPS 2 PRECEDING)"),
        "GROUPS frames",
    );
    fails(
        &over("FIRST_VALUE(a) IGNORE NULLS OVER (ORDER BY b)"),
        "NULLS in FIRST_VALUE",
    );
    fails(
        "SELECT a FROM t WHERE ROW_NUMBER() OVER () = 1",
        "cannot be used in WHERE",
    );
}

#[test]
fn blocks_sets_and_limits() {
    has(
        "WITH c (x, y) AS (SELECT a, b FROM t) SELECT x FROM c WHERE y > 1",
        &["WITH c AS (FOR t2 IN t RETURN { x: t2.a, y: t2.b })"],
    );
    has(
        "SELECT a FROM t WHERE b IN (WITH c AS (SELECT d FROM u) SELECT d FROM c)",
        &["(LET c = (FOR u2 IN u RETURN { d: u2.d }) FOR c2 IN c RETURN c2.d)"],
    );
    has(
        "WITH RECURSIVE c AS (SELECT a FROM t UNION ALL SELECT t.a FROM t JOIN c ON t.p = c.a) SELECT a FROM c",
        &["WITH RECURSIVE c AS (", "UNION ALL"],
    );
    has(
        "(SELECT a FROM t ORDER BY b LIMIT 3) ORDER BY a DESC LIMIT 2",
        &["SORT t2.b ASC LIMIT 3", "SORT _r1.a DESC", "LIMIT 2"],
    );
    has(
        "(SELECT a FROM t) UNION ALL (SELECT a FROM u) ORDER BY 1 LIMIT 1 OFFSET 1",
        &["UNION ALL", "SORT _r1.a ASC", "LIMIT 1, 1"],
    );
    has("SELECT a FROM t INTERSECT SELECT a FROM u", &["INTERSECT"]);
    has("SELECT a FROM t EXCEPT SELECT a FROM u", &["EXCEPT"]);
    has(
        "SELECT * FROM (VALUES (1, 2), (3, 4)) AS v(a, b)",
        &["[{ a: 1, b: 2 }, { a: 3, b: 4 }]"],
    );
    has("VALUES (1, 2)", &["[{ column1: 1, column2: 2 }]"]);
    has("SELECT a FROM t FETCH FIRST 3 ROWS ONLY", &["LIMIT 3"]);
    has("SELECT a FROM t FETCH FIRST ROW ONLY", &["LIMIT 1"]);
    has("SELECT a FROM t LIMIT ALL OFFSET 2", &["LIMIT 2, "]);
    has("SELECT a FROM t LIMIT ?", &["LIMIT @p1"]);
    assert!(!ok("SELECT a FROM t LIMIT NULL").contains("LIMIT"));
    for (sql, needle) in [
        (
            "SELECT a FROM t INTERSECT ALL SELECT a FROM u",
            "INTERSECT ALL",
        ),
        (
            "SELECT * FROM (VALUES (1, 2), (3)) AS v(a, b)",
            "has 1 values",
        ),
        ("SELECT a FROM t FETCH FIRST 3 ROWS WITH TIES", "WITH TIES"),
        ("SELECT a FROM t LIMIT 1.5", "take a whole number"),
        ("SELECT a FROM t ORDER BY 3", "the SELECT has 1 columns"),
        ("SELECT * FROM t ORDER BY 1", "needs named columns"),
        (
            "SELECT a FROM t UNION SELECT a FROM u ORDER BY a + 1",
            "sort by a",
        ),
        ("SELECT 1 WHERE true", "WHERE without FROM"),
        ("SELECT COUNT(*)", "an aggregate without FROM"),
        ("SELECT *", "needs a FROM"),
        ("SELECT z.* FROM users u", "no table or alias z"),
        (
            "SELECT a FROM t WHERE b = (SELECT c, d FROM u)",
            "returns 2",
        ),
        ("SELECT a FROM t FOR UPDATE", "FOR UPDATE"),
        ("SELECT TOP 3 a FROM t", "TOP"),
        ("INSERT INTO u (a) SELECT * FROM t", "matched by position"),
    ] {
        fails(sql, needle);
    }
}

#[test]
fn group_by_forms() {
    has(
        "SELECT a, COUNT(*) FROM t GROUP BY 1",
        &["COLLECT a = t2.a"],
    );
    has(
        "SELECT a, b, COUNT(*) FROM t GROUP BY a, b WITH ROLLUP",
        &["b = t2.b ROLLUP"],
    );
    has(
        "SELECT a, b, COUNT(*) FROM t GROUP BY a, b WITH CUBE",
        &["b = t2.b CUBE"],
    );
    has(
        "SELECT a, COUNT(*) FROM t GROUP BY a, ROLLUP (b)",
        &["COLLECT a = t2.a, b = t2.b", "UNION ALL"],
    );
    fails("SELECT * FROM t GROUP BY a", "cannot be grouped");
    fails("SELECT a FROM t GROUP BY ALL", "GROUP BY ALL");
    fails("SELECT a FROM t GROUP BY 4", "no such column");
    fails(
        "SELECT a FROM t GROUP BY SUM(b)",
        "cannot be a GROUP BY key",
    );
    fails(
        "SELECT a, COUNT(*) FROM t GROUP BY a WITH TOTALS",
        "WITH TOTALS",
    );
}

#[test]
fn joins_and_whole_rows() {
    has(
        "SELECT u.*, o.total FROM users u JOIN orders o ON o.uid = u._key",
        &["MERGE(u, { total: o.total })"],
    );
    has(
        "SELECT u.name, o.* FROM users u JOIN orders o ON o.uid = u._key",
        &["MERGE({ name: u.name }, o)"],
    );
    has(
        "SELECT t.a FROM t JOIN u USING (id, kind)",
        &["t2.id == u2.id", "t2.kind == u2.kind"],
    );
    has(
        "SELECT t.a FROM t CROSS JOIN u",
        &["FOR t2 IN t", "FOR u2 IN u"],
    );
    for (sql, needle) in [
        (
            "SELECT t.a FROM t JOIN u ON u.x = t.a JOIN v USING (id)",
            "after a single table",
        ),
        ("SELECT t.a FROM t NATURAL JOIN u", "NATURAL JOIN"),
        ("SELECT t.a FROM t JOIN u ON SUM(u.x) = 1", "JOIN condition"),
        (
            "SELECT t.a FROM t LEFT SEMI JOIN u ON u.x = t.a",
            "this kind of join",
        ),
        (
            "SELECT a FROM (t JOIN u ON t.a = u.b)",
            "parenthesized joins",
        ),
        ("SELECT a FROM t AS x (c1, c2)", "after a table alias"),
        ("SELECT a FROM generate_series(1, 3)", "in FROM"),
    ] {
        fails(sql, needle);
    }
}
