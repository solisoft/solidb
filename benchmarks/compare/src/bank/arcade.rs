//! ArcadeDB through its HTTP API, in SQL. One HTTP/1.1 keep-alive
//! connection per worker, basic authentication. Whether a commit is
//! flushed before it is acknowledged is a setting of the server
//! (`txWalFlush=2`, an fsync, which `bank.sh` gives it): nothing in a
//! request asks for it.
//!
//! Two ways to move money:
//!
//! - `session`: an HTTP transaction, five requests. `POST
//!   /api/v1/begin/{db}` answers with an `arcadedb-session-id`; under it
//!   the conditional debit (`UPDATE accounts SET balance = balance - :x
//!   WHERE id = :k AND balance >= :x`, which answers the count of records
//!   it changed), the credit and the ledger row; then `POST
//!   /api/v1/commit/{db}`. The shape of SoliDB's `query` mode and of
//!   ArangoDB's `stream`.
//! - `script`: the same three statements between `BEGIN` and `COMMIT` in
//!   one `sqlscript` command, one request: the shape of SoliDB's
//!   `run_transaction`, of ArangoDB's `js` and of PostgreSQL's function.
//!
//! Two transactions that write the same account do not wait for each
//! other and neither is refused at its write: the second to commit is, with
//! a `ConcurrentModificationException` (HTTP 503), and the transfer is
//! retried.
//!
//! The auditor sums every balance while transfers run, and the total must
//! be the one loaded. In ArcadeDB a `SELECT sum(balance) … FROM accounts`
//! reads each page as it stands when the scan reaches it, so with accounts
//! on several pages it adds a debit to a credit not yet committed: at
//! 10,000 accounts, 1,711 totals of 1,989 were wrong at one client, and
//! as many in a transaction begun at `REPEATABLE_READ`, which keeps a page
//! as first read but takes no snapshot of the type. With 10 accounts, one
//! page, none was. The read that is right locks the type for its
//! transaction (`LOCK TYPE accounts`), and transfers wait for it: that is
//! the auditor's read here. `ARCADE_AUDIT=plain` or `=repeatable` sends
//! the other two.

use super::{Attempt, Res, Totals, Transfer};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;

const DB: &str = "bank";
const SESSION: &str = "arcadedb-session-id";

const SCHEMA: [&str; 12] = [
    "CREATE DOCUMENT TYPE accounts",
    "CREATE PROPERTY accounts.id LONG",
    "CREATE PROPERTY accounts.balance LONG",
    "CREATE INDEX ON accounts (id) UNIQUE",
    "CREATE DOCUMENT TYPE transfers",
    "CREATE PROPERTY transfers.key STRING",
    "CREATE PROPERTY transfers.w LONG",
    "CREATE PROPERTY transfers.seq LONG",
    "CREATE PROPERTY transfers.src LONG",
    "CREATE PROPERTY transfers.dst LONG",
    "CREATE PROPERTY transfers.amount LONG",
    "CREATE INDEX ON transfers (key) UNIQUE",
];

const Q_DEBIT: &str = "UPDATE accounts SET balance = balance - :x WHERE id = :k AND balance >= :x";
const Q_CREDIT: &str = "UPDATE accounts SET balance = balance + :x WHERE id = :k";
const Q_LEDGER: &str = "INSERT INTO transfers SET key = :id, w = :w, seq = :seq, src = :src, \
     dst = :dst, amount = :x RETURN @rid";
const Q_AUDIT: &str = "SELECT sum(balance) AS s, count(*) AS n, min(balance) AS lo FROM accounts";
const SCRIPT_AUDIT_LOCKED: &str = "BEGIN; LOCK TYPE accounts; \
     LET $r = SELECT sum(balance) AS s, count(*) AS n, min(balance) AS lo FROM accounts; \
     COMMIT; RETURN $r;";

/// The `script` mode's transaction: false when the debit matched nothing
/// (and nothing was written), true once all three statements ran.
const SCRIPT_TRANSFER: &str = "BEGIN; \
     LET $d = UPDATE accounts SET balance = balance - :x WHERE id = :src AND balance >= :x; \
     IF ($d[0].count = 0) { ROLLBACK; RETURN false; } \
     UPDATE accounts SET balance = balance + :x WHERE id = :dst; \
     INSERT INTO transfers SET key = :id, w = :w, seq = :seq, src = :src, dst = :dst, amount = :x; \
     COMMIT; RETURN true;";

pub struct Arcade {
    url: String,
    password: String,
}

pub struct Conn {
    http: reqwest::Client,
    url: String,
    password: String,
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .pool_max_idle_per_host(1)
        .tcp_nodelay(true)
        .timeout(Duration::from_secs(30))
        .build()
        .expect("http client")
}

fn int(v: &Value) -> i64 {
    v.as_i64()
        .or_else(|| v.as_f64().map(|f| f.round() as i64))
        .unwrap_or(i64::MIN)
}

/// One request's outcome: the status, the session it opened if any, and
/// the body; or no answer.
async fn send(rb: reqwest::RequestBuilder) -> Result<(u16, Option<String>, Value), String> {
    let r = rb.send().await.map_err(|e| e.to_string())?;
    let status = r.status().as_u16();
    let session = r
        .headers()
        .get(SESSION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let text = r.text().await.map_err(|e| e.to_string())?;
    Ok((
        status,
        session,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    ))
}

/// A refusal as an attempt's outcome: a conflict to retry, or a failure.
fn refused(what: &str, status: u16, body: &Value) -> Attempt {
    let exception = body["exception"].as_str().unwrap_or_default();
    let conflict = exception.ends_with("ConcurrentModificationException")
        || exception.ends_with("NeedRetryException")
        || exception.ends_with("TimeoutException");
    if conflict {
        Attempt::Conflict(format!("{what}: {exception}"))
    } else {
        Attempt::Failed(format!("{what}: HTTP {status}: {body}"))
    }
}

impl Arcade {
    pub fn new(addr: &str, password: &str) -> Self {
        Arcade {
            url: format!("http://{addr}/api/v1"),
            password: password.to_string(),
        }
    }

    pub async fn connect(&self) -> Res<Conn> {
        Ok(Conn {
            http: client(),
            url: self.url.clone(),
            password: self.password.clone(),
        })
    }

    pub async fn ready(&self) -> Res<()> {
        let c = self.connect().await?;
        let (s, _, v) = send(c.auth(c.http.get(format!("{}/ready", self.url)))).await?;
        if !(200..300).contains(&s) {
            return Err(format!("ready: HTTP {s}: {v}").into());
        }
        Ok(())
    }

    pub async fn reset(&self, accounts: u32, initial: i64) -> Res<()> {
        let c = self.connect().await?;
        let server = format!("{}/server", self.url);
        let _ = send(
            c.auth(c.http.post(&server))
                .json(&json!({"command": format!("drop database {DB}")})),
        )
        .await;
        c.ok(c
            .http
            .post(&server)
            .json(&json!({"command": format!("create database {DB}")})))
            .await?;
        for statement in SCHEMA {
            c.rows("command", "sql", statement, json!({})).await?;
        }
        // 10,000 accounts a transaction.
        let mut lo = 0u32;
        while lo < accounts {
            let hi = (lo + 10_000).min(accounts);
            c.rows(
                "command",
                "sqlscript",
                "LET $i = :lo; WHILE ($i < :hi) { INSERT INTO accounts SET id = $i, balance = :b; LET $i = $i + 1; }",
                json!({"lo": lo, "hi": hi, "b": initial}),
            )
            .await?;
            lo = hi;
        }
        Ok(())
    }

    pub async fn balances(&self) -> Res<Vec<(u32, i64)>> {
        let c = self.connect().await?;
        let rows = c
            .rows(
                "query",
                "sql",
                "SELECT id, balance FROM accounts",
                json!({}),
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| (int(&r["id"]) as u32, int(&r["balance"])))
            .collect())
    }

    /// Per account: (debited, credited) by the ledger.
    pub async fn ledger_by_account(&self) -> Res<HashMap<u32, (i64, i64)>> {
        let c = self.connect().await?;
        let mut out: HashMap<u32, (i64, i64)> = HashMap::new();
        for r in c
            .rows(
                "query",
                "sql",
                "SELECT src AS a, sum(amount) AS s FROM transfers GROUP BY src",
                json!({}),
            )
            .await?
        {
            out.entry(int(&r["a"]) as u32).or_default().0 = int(&r["s"]);
        }
        for r in c
            .rows(
                "query",
                "sql",
                "SELECT dst AS a, sum(amount) AS s FROM transfers GROUP BY dst",
                json!({}),
            )
            .await?
        {
            out.entry(int(&r["a"]) as u32).or_default().1 = int(&r["s"]);
        }
        Ok(out)
    }

    /// Per worker: (rows, sum of seq, sum of seq² mod 1,000,003).
    pub async fn ledger_by_worker(&self) -> Res<HashMap<u32, (u64, u64, u64)>> {
        let c = self.connect().await?;
        let rows = c
            .rows(
                "query",
                "sql",
                "SELECT w, count(*) AS n, sum(seq) AS s, sum((seq * seq) % 1000003) AS s2 \
                 FROM transfers GROUP BY w",
                json!({}),
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| {
                (
                    int(&r["w"]) as u32,
                    (
                        int(&r["n"]) as u64,
                        int(&r["s"]) as u64,
                        int(&r["s2"]) as u64,
                    ),
                )
            })
            .collect())
    }

    pub async fn present(&self, id: &str) -> Res<bool> {
        let c = self.connect().await?;
        let rows = c
            .rows(
                "query",
                "sql",
                "SELECT count(*) AS n FROM transfers WHERE key = :id",
                json!({ "id": id }),
            )
            .await?;
        Ok(rows.first().is_some_and(|r| int(&r["n"]) > 0))
    }
}

impl Conn {
    fn auth(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        rb.basic_auth("root", Some(&self.password))
    }

    async fn ok(&self, rb: reqwest::RequestBuilder) -> Res<Value> {
        let (s, _, v) = send(self.auth(rb)).await?;
        if !(200..300).contains(&s) {
            return Err(format!("HTTP {s}: {v}").into());
        }
        Ok(v)
    }

    fn statement(
        &self,
        endpoint: &str,
        language: &str,
        text: &str,
        params: Value,
    ) -> reqwest::RequestBuilder {
        // Without a limit an answer stops at 20,000 rows.
        self.auth(self.http.post(format!("{}/{endpoint}/{DB}", self.url)))
            .json(&json!({"language": language, "command": text, "params": params, "limit": 100_000_000}))
    }

    /// Every row of a statement outside any transaction.
    async fn rows(
        &self,
        endpoint: &str,
        language: &str,
        text: &str,
        params: Value,
    ) -> Res<Vec<Value>> {
        let (s, _, v) = send(self.statement(endpoint, language, text, params)).await?;
        if !(200..300).contains(&s) {
            return Err(format!("HTTP {s}: {v}").into());
        }
        Ok(v["result"].as_array().cloned().unwrap_or_default())
    }

    pub async fn audit(&mut self) -> Res<Totals> {
        // See the module's notes on the auditor. ARCADE_AUDIT=plain and
        // =repeatable are the two reads that return totals that never were.
        let how = std::env::var("ARCADE_AUDIT").unwrap_or_default();
        let rows = if how == "repeatable" {
            let begin = self
                .auth(self.http.post(format!("{}/begin/{DB}", self.url)))
                .json(&json!({"isolationLevel": "REPEATABLE_READ"}));
            let (status, session, v) = send(begin).await?;
            let tx = session.ok_or_else(|| format!("audit begin: HTTP {status}: {v}"))?;
            let read = send(
                self.statement("query", "sql", Q_AUDIT, json!({}))
                    .header(SESSION, &tx),
            )
            .await;
            let rollback = self.auth(self.http.post(format!("{}/rollback/{DB}", self.url)));
            let _ = rollback.header(SESSION, &tx).send().await;
            let (status, _, v) = read?;
            if !(200..300).contains(&status) {
                return Err(format!("audit: HTTP {status}: {v}").into());
            }
            v["result"].as_array().cloned().unwrap_or_default()
        } else if how == "plain" {
            self.rows("query", "sql", Q_AUDIT, json!({})).await?
        } else {
            self.rows("command", "sqlscript", SCRIPT_AUDIT_LOCKED, json!({}))
                .await?
        };
        let r = rows.first().ok_or("audit: no row")?;
        Ok(Totals {
            sum: int(&r["s"]),
            count: int(&r["n"]) as u64,
            min: int(&r["lo"]),
        })
    }

    pub async fn transfer(&mut self, mode: &str, t: &Transfer) -> Attempt {
        if mode == "script" {
            return self.transfer_in_one(t).await;
        }
        let begin = send(self.auth(self.http.post(format!("{}/begin/{DB}", self.url)))).await;
        let tx = match begin {
            Err(e) => return Attempt::Lost(e),
            Ok((s, _, v)) if !(200..300).contains(&s) => return refused("begin", s, &v),
            Ok((_, Some(session), _)) => session,
            Ok((_, None, v)) => return Attempt::Failed(format!("begin: no session: {v}")),
        };
        if let Err(outcome) = self.session_body(&tx, t).await {
            if !matches!(outcome, Attempt::Lost(_)) {
                let rollback = self.auth(self.http.post(format!("{}/rollback/{DB}", self.url)));
                let _ = rollback.header(SESSION, &tx).send().await;
            }
            return outcome;
        }
        let commit = self.auth(self.http.post(format!("{}/commit/{DB}", self.url)));
        match send(commit.header(SESSION, &tx)).await {
            Err(e) => Attempt::Unknown(e),
            Ok((s, _, _)) if (200..300).contains(&s) => Attempt::Committed,
            Ok((s, _, v)) => refused("commit", s, &v),
        }
    }

    /// Records a statement of the transaction changed, or how it was refused.
    async fn step(&self, tx: &str, text: &str, params: Value, what: &str) -> Result<i64, Attempt> {
        match send(
            self.statement("command", "sql", text, params)
                .header(SESSION, tx),
        )
        .await
        {
            Err(e) => Err(Attempt::Lost(e)),
            Ok((s, _, v)) if (200..300).contains(&s) => Ok(int(&v["result"][0]["count"])),
            Ok((s, _, v)) => Err(refused(what, s, &v)),
        }
    }

    async fn session_body(&self, tx: &str, t: &Transfer) -> Result<(), Attempt> {
        let debited = self
            .step(tx, Q_DEBIT, json!({"k": t.from, "x": t.amount}), "debit")
            .await?;
        if debited == 0 {
            return Err(Attempt::Insufficient);
        }
        let credited = self
            .step(tx, Q_CREDIT, json!({"k": t.to, "x": t.amount}), "credit")
            .await?;
        if credited == 0 {
            return Err(Attempt::Failed("credit: account missing".into()));
        }
        let ledger = json!({
            "id": t.id(), "w": t.w, "seq": t.seq, "src": t.from, "dst": t.to, "x": t.amount,
        });
        self.step(tx, Q_LEDGER, ledger, "ledger").await?;
        Ok(())
    }

    /// The `script` mode: one request, begun and committed by the server.
    async fn transfer_in_one(&mut self, t: &Transfer) -> Attempt {
        let params = json!({
            "id": t.id(), "w": t.w, "seq": t.seq, "src": t.from, "dst": t.to, "x": t.amount,
        });
        match send(self.statement("command", "sqlscript", SCRIPT_TRANSFER, params)).await {
            // The request carried the commit: no answer means unknown.
            Err(e) => Attempt::Unknown(e),
            Ok((s, _, v)) if (200..300).contains(&s) => match v["result"][0]["value"].as_bool() {
                Some(true) => Attempt::Committed,
                Some(false) => Attempt::Insufficient,
                None => Attempt::Failed(format!("script: no result: {v}")),
            },
            Ok((s, _, v)) => refused("script", s, &v),
        }
    }
}
