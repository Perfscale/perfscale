//! TPC-A transaction core / TPC-B database workload.

use serde_json::{json, Value};
use sqlx::{Encode, Executor, Type};
use std::time::Instant;
use tokio::time::Duration;

use super::super::actions::{err, ActionOutput, LogTag};
use super::super::context::Context;
use super::super::resources::{DbPool, DbState};
use super::super::ws::{bool_param, u64_param};
use super::{
    classify, db_fail_ref, error_chain, error_metrics, mysql_row_to_json, out_logs, pg_row_to_json,
    run_query, sqlite_row_to_json, take_conn, DbConnRef,
};

const DEFAULT_BRANCHES: u64 = 1;
const DEFAULT_ACCOUNTS_PER_BRANCH: u64 = 100_000;
const DEFAULT_TELLERS_PER_BRANCH: u64 = 10;
const DEFAULT_TX_TIMEOUT_MS: u64 = 30_000;
/// Default `max_retries` for lock-contention failures of one TPC-A/B
/// transaction (`pgbench --max-tries` semantics: 0 disables retries).
const DEFAULT_MAX_RETRIES: u64 = 3;
const DEFAULT_INIT_TIMEOUT_MS: u64 = 300_000;
const INSERT_BATCH: u64 = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TpcShape {
    branches: u64,
    accounts_per_branch: u64,
    tellers_per_branch: u64,
}

fn parse_shape(params: &Value) -> Result<TpcShape, String> {
    let shape = TpcShape {
        branches: params
            .get("branches")
            .map(|v| u64_param(v, DEFAULT_BRANCHES))
            .unwrap_or(DEFAULT_BRANCHES),
        accounts_per_branch: params
            .get("accounts_per_branch")
            .map(|v| u64_param(v, DEFAULT_ACCOUNTS_PER_BRANCH))
            .unwrap_or(DEFAULT_ACCOUNTS_PER_BRANCH),
        tellers_per_branch: params
            .get("tellers_per_branch")
            .map(|v| u64_param(v, DEFAULT_TELLERS_PER_BRANCH))
            .unwrap_or(DEFAULT_TELLERS_PER_BRANCH),
    };
    if shape.branches == 0 {
        return Err("'branches' must be at least 1".into());
    }
    if shape.accounts_per_branch == 0 {
        return Err("'accounts_per_branch' must be at least 1".into());
    }
    if shape.tellers_per_branch == 0 {
        return Err("'tellers_per_branch' must be at least 1".into());
    }
    shape
        .branches
        .checked_mul(shape.accounts_per_branch.max(shape.tellers_per_branch))
        .filter(|n| *n <= i64::MAX as u64)
        .ok_or_else(|| "TPC-A/B id space exceeds the signed 64-bit range".to_string())?;
    Ok(shape)
}

fn timeout(params: &Value, default: u64) -> u64 {
    params
        .get("timeout_ms")
        .map(|v| u64_param(v, default))
        .unwrap_or(default)
}

const DDL: &[&str] = &[
    "CREATE TABLE tpc_branch (\
        bid BIGINT PRIMARY KEY, \
        bbalance BIGINT NOT NULL, \
        filler CHAR(88) NOT NULL\
    )",
    "CREATE TABLE tpc_teller (\
        tid BIGINT PRIMARY KEY, \
        bid BIGINT NOT NULL, \
        tbalance BIGINT NOT NULL, \
        filler CHAR(84) NOT NULL, \
        FOREIGN KEY (bid) REFERENCES tpc_branch(bid)\
    )",
    "CREATE TABLE tpc_account (\
        aid BIGINT PRIMARY KEY, \
        bid BIGINT NOT NULL, \
        abalance BIGINT NOT NULL, \
        filler CHAR(84) NOT NULL, \
        FOREIGN KEY (bid) REFERENCES tpc_branch(bid)\
    )",
    "CREATE TABLE tpc_history (\
        aid BIGINT NOT NULL, \
        bid BIGINT NOT NULL, \
        tid BIGINT NOT NULL, \
        hamount BIGINT NOT NULL, \
        hdata CHAR(24) NOT NULL, \
        hdate TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP, \
        FOREIGN KEY (aid) REFERENCES tpc_account(aid), \
        FOREIGN KEY (bid) REFERENCES tpc_branch(bid), \
        FOREIGN KEY (tid) REFERENCES tpc_teller(tid)\
    )",
    "CREATE INDEX tpc_teller_bid_idx ON tpc_teller(bid)",
    "CREATE INDEX tpc_account_bid_idx ON tpc_account(bid)",
    "CREATE INDEX tpc_history_aid_idx ON tpc_history(aid)",
];

const DROP_DDL: &[&str] = &[
    "DROP TABLE IF EXISTS tpc_history",
    "DROP TABLE IF EXISTS tpc_account",
    "DROP TABLE IF EXISTS tpc_teller",
    "DROP TABLE IF EXISTS tpc_branch",
];

async fn execute_ddl<DB>(pool: &sqlx::Pool<DB>, statements: &[&str]) -> Result<(), sqlx::Error>
where
    DB: sqlx::Database + sqlx::database::HasStatementCache,
    for<'c> &'c sqlx::Pool<DB>: Executor<'c, Database = DB>,
    for<'q> <DB as sqlx::Database>::Arguments<'q>: sqlx::IntoArguments<'q, DB>,
{
    for statement in statements {
        sqlx::query::<DB>(statement).execute(pool).await?;
    }
    Ok(())
}

struct SqlOps<DB: sqlx::Database> {
    row_fn: fn(&DB::Row) -> Value,
    rows_affected_fn: fn(&DB::QueryResult) -> u64,
    placeholder: fn(usize) -> String,
}

fn pg_placeholder(index: usize) -> String {
    format!("${index}")
}

fn question_placeholder(_: usize) -> String {
    "?".into()
}

fn pg_ops() -> SqlOps<sqlx::Postgres> {
    SqlOps {
        row_fn: pg_row_to_json,
        rows_affected_fn: |r| r.rows_affected(),
        placeholder: pg_placeholder,
    }
}

fn mysql_ops() -> SqlOps<sqlx::MySql> {
    SqlOps {
        row_fn: mysql_row_to_json,
        rows_affected_fn: |r| r.rows_affected(),
        placeholder: question_placeholder,
    }
}

fn sqlite_ops() -> SqlOps<sqlx::Sqlite> {
    SqlOps {
        row_fn: sqlite_row_to_json,
        rows_affected_fn: |r| r.rows_affected(),
        placeholder: question_placeholder,
    }
}

fn insert_sql(prefix: &str, rows: u64, columns: usize, placeholder: fn(usize) -> String) -> String {
    let mut sql = String::from(prefix);
    let mut bind = 1;
    for row in 0..rows {
        sql.push_str(if row == 0 { " (" } else { ", (" });
        for column in 0..columns {
            if column > 0 {
                sql.push_str(", ");
            }
            sql.push_str(&placeholder(bind));
            bind += 1;
        }
        sql.push(')');
    }
    sql
}

async fn load_data<DB>(
    pool: &sqlx::Pool<DB>,
    shape: TpcShape,
    ops: SqlOps<DB>,
) -> Result<(), sqlx::Error>
where
    DB: sqlx::Database + sqlx::database::HasStatementCache,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    for<'q> bool: Encode<'q, DB> + Type<DB>,
    for<'q> i64: Encode<'q, DB> + Type<DB>,
    for<'q> f64: Encode<'q, DB> + Type<DB>,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'q> String: Encode<'q, DB> + Type<DB>,
    for<'q> Option<String>: Encode<'q, DB> + Type<DB>,
    for<'q> <DB as sqlx::Database>::Arguments<'q>: sqlx::IntoArguments<'q, DB>,
{
    let mut tx = pool.begin().await?;
    for branch in 1..=shape.branches {
        let sql = insert_sql(
            "INSERT INTO tpc_branch (bid, bbalance, filler) VALUES",
            1,
            3,
            ops.placeholder,
        );
        let params = json!([branch, 0, "x".repeat(88)]);
        run_query(
            &mut *tx,
            &sql,
            params.as_array().unwrap(),
            0,
            false,
            false,
            ops.row_fn,
            ops.rows_affected_fn,
        )
        .await?;

        for (table, count, id_column) in [
            ("tpc_teller", shape.tellers_per_branch, "tid"),
            ("tpc_account", shape.accounts_per_branch, "aid"),
        ] {
            for start in (1..=count).step_by(INSERT_BATCH as usize) {
                let end = (start + INSERT_BATCH - 1).min(count);
                let rows = end - start + 1;
                let sql = insert_sql(
                    &format!(
                        "INSERT INTO {table} ({id_column}, bid, {}balance, filler) VALUES",
                        if table == "tpc_teller" { "t" } else { "a" }
                    ),
                    rows,
                    4,
                    ops.placeholder,
                );
                let mut params = Vec::with_capacity(rows as usize * 4);
                for offset in start..=end {
                    let id = (branch - 1) * count + offset;
                    params.extend([json!(id), json!(branch), json!(0), json!("x".repeat(84))]);
                }
                run_query(
                    &mut *tx,
                    &sql,
                    &params,
                    0,
                    false,
                    false,
                    ops.row_fn,
                    ops.rows_affected_fn,
                )
                .await?;
            }
        }
    }
    tx.commit().await
}

async fn init_on_pool<DB>(
    pool: &sqlx::Pool<DB>,
    shape: TpcShape,
    drop_existing: bool,
    ops: SqlOps<DB>,
) -> Result<(), sqlx::Error>
where
    DB: sqlx::Database + sqlx::database::HasStatementCache,
    for<'c> &'c sqlx::Pool<DB>: Executor<'c, Database = DB>,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    for<'q> bool: Encode<'q, DB> + Type<DB>,
    for<'q> i64: Encode<'q, DB> + Type<DB>,
    for<'q> f64: Encode<'q, DB> + Type<DB>,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'q> String: Encode<'q, DB> + Type<DB>,
    for<'q> Option<String>: Encode<'q, DB> + Type<DB>,
    for<'q> <DB as sqlx::Database>::Arguments<'q>: sqlx::IntoArguments<'q, DB>,
{
    if drop_existing {
        execute_ddl(pool, DROP_DDL).await?;
    }
    execute_ddl(pool, DDL).await?;
    load_data(pool, shape, ops).await
}

pub(crate) async fn tpcab_init_action(
    params: &Value,
    ctx: &Context,
    step_name: &str,
) -> ActionOutput {
    let shape = match parse_shape(params) {
        Ok(shape) => shape,
        Err(msg) => return err(step_name, &msg),
    };
    let drop_existing = params.get("drop_existing").map(bool_param).unwrap_or(false);
    let timeout_ms = timeout(params, DEFAULT_INIT_TIMEOUT_MS);
    let (id, mut conn) = match take_conn(params, ctx) {
        Ok(pair) => pair,
        Err(msg) => return err(step_name, &msg),
    };
    let rejection = match (conn.per_query, conn.tx.is_some()) {
        (true, _) => Some("TPC-A/B initialization requires a persistent connection"),
        (false, true) => Some("TPC-A/B initialization cannot run inside an open transaction"),
        (false, false) => None,
    };
    if let Some(why) = rejection {
        ctx.resources.put_back_db(id, conn);
        return err(step_name, why);
    }
    let driver = conn.driver;
    let target = conn.target.clone();
    drop(conn.held.take());

    let started = Instant::now();
    let result = tokio::time::timeout(Duration::from_millis(timeout_ms), async {
        match &conn.state {
            DbState::Pool(DbPool::Pg(pool)) => {
                init_on_pool(pool, shape, drop_existing, pg_ops()).await
            }
            DbState::Pool(DbPool::My(pool)) => {
                init_on_pool(pool, shape, drop_existing, mysql_ops()).await
            }
            DbState::Pool(DbPool::Sqlite(pool)) => {
                init_on_pool(pool, shape, drop_existing, sqlite_ops()).await
            }
            DbState::Profile(_) => unreachable!("per-query connections were rejected above"),
        }
    })
    .await;
    let duration_ms = started.elapsed().as_secs_f64() * 1000.0;
    ctx.resources.put_back_db(id, conn);

    match result {
        Ok(Ok(())) => ActionOutput {
            value: json!({
                "initialized": true,
                "branches": shape.branches,
                "accounts_per_branch": shape.accounts_per_branch,
                "tellers_per_branch": shape.tellers_per_branch,
                "accounts": shape.branches * shape.accounts_per_branch,
                "tellers": shape.branches * shape.tellers_per_branch,
                "duration_ms": duration_ms,
                "metrics": {
                    "db_tpcab_init_duration": [duration_ms],
                    "db_errors": 0,
                },
            }),
            logs: out_logs(ctx, || {
                format!(
                    "{} {target} [{id}] → TPC-A/B initialized: {} branches, {} accounts, {} tellers ({duration_ms:.2}ms)",
                    driver.as_str(),
                    shape.branches,
                    shape.branches * shape.accounts_per_branch,
                    shape.branches * shape.tellers_per_branch,
                )
            }),
            success: true,
            http_sample: None,
        },
        Ok(Err(e)) => init_failure(
            step_name,
            driver,
            &target,
            id,
            classify(&e, driver),
            &error_chain(&e),
            duration_ms,
        ),
        Err(_) => init_failure(
            step_name,
            driver,
            &target,
            id,
            "timeout",
            &format!("TPC-A/B initialization TIMEOUT after {duration_ms:.2}ms"),
            duration_ms,
        ),
    }
}

fn init_failure(
    step_name: &str,
    driver: super::DbDriver,
    target: &str,
    id: &str,
    class: &str,
    detail: &str,
    duration_ms: f64,
) -> ActionOutput {
    let mut metrics = error_metrics(class);
    metrics.insert("db_tpcab_init_duration".into(), json!([duration_ms]));
    ActionOutput {
        value: json!({
            "initialized": false,
            "error": detail,
            "error_kind": class,
            "duration_ms": duration_ms,
            "metrics": Value::Object(metrics),
        }),
        logs: vec![(
            LogTag::Err,
            format!(
                "{step_name}: {} {target} [{id}] → TPC-A/B init ERROR ({class}): {detail}",
                driver.as_str()
            ),
        )],
        success: false,
        http_sample: None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TxIds {
    aid: i64,
    bid: i64,
    tid: i64,
    delta: i64,
}

fn random_ids(ctx: &Context, shape: TpcShape) -> Result<TxIds, String> {
    let mut gen = ctx.new_generator()?;
    gen.begin_message();
    let mut random = |min: u64, max: u64| -> Result<u64, String> {
        gen.expand(&format!("${{rand({min},{max})}}"))?
            .parse::<u64>()
            .map_err(|e| format!("TPC-A/B random id generation failed: {e}"))
    };
    let home = (ctx.vu_id.saturating_sub(1) % shape.branches) + 1;
    let bid = if random(1, 100)? <= 85 {
        home
    } else {
        random(1, shape.branches)?
    };
    let aid = (bid - 1) * shape.accounts_per_branch + random(1, shape.accounts_per_branch)?;
    let tid = (bid - 1) * shape.tellers_per_branch + random(1, shape.tellers_per_branch)?;
    Ok(TxIds {
        aid: aid as i64,
        bid: bid as i64,
        tid: tid as i64,
        delta: random(1, 1_000)? as i64,
    })
}

async fn update_balance<DB>(
    conn: &mut DB::Connection,
    table: &str,
    id_column: &str,
    balance_column: &str,
    id: i64,
    delta: i64,
    ops: &SqlOps<DB>,
) -> Result<(), sqlx::Error>
where
    DB: sqlx::Database + sqlx::database::HasStatementCache,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    for<'q> bool: Encode<'q, DB> + Type<DB>,
    for<'q> i64: Encode<'q, DB> + Type<DB>,
    for<'q> f64: Encode<'q, DB> + Type<DB>,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'q> String: Encode<'q, DB> + Type<DB>,
    for<'q> Option<String>: Encode<'q, DB> + Type<DB>,
    for<'q> <DB as sqlx::Database>::Arguments<'q>: sqlx::IntoArguments<'q, DB>,
{
    let sql = format!(
        "UPDATE {table} SET {balance_column} = {balance_column} + {} WHERE {id_column} = {}",
        (ops.placeholder)(1),
        (ops.placeholder)(2),
    );
    let params = json!([delta, id]);
    let outcome = run_query(
        conn,
        &sql,
        params.as_array().unwrap(),
        0,
        false,
        false,
        ops.row_fn,
        ops.rows_affected_fn,
    )
    .await?;
    if outcome.rows_affected == 1 {
        Ok(())
    } else {
        Err(sqlx::Error::RowNotFound)
    }
}

async fn run_transaction<DB>(
    pool: &sqlx::Pool<DB>,
    ids: TxIds,
    ops: SqlOps<DB>,
) -> Result<i64, sqlx::Error>
where
    DB: sqlx::Database + sqlx::database::HasStatementCache,
    for<'c> &'c mut DB::Connection: Executor<'c, Database = DB>,
    for<'q> bool: Encode<'q, DB> + Type<DB>,
    for<'q> i64: Encode<'q, DB> + Type<DB>,
    for<'q> f64: Encode<'q, DB> + Type<DB>,
    for<'q> &'q str: Encode<'q, DB> + Type<DB>,
    for<'q> String: Encode<'q, DB> + Type<DB>,
    for<'q> Option<String>: Encode<'q, DB> + Type<DB>,
    for<'q> <DB as sqlx::Database>::Arguments<'q>: sqlx::IntoArguments<'q, DB>,
{
    let mut tx = pool.begin().await?;
    for (table, id_column, balance_column, id) in [
        ("tpc_account", "aid", "abalance", ids.aid),
        ("tpc_teller", "tid", "tbalance", ids.tid),
        ("tpc_branch", "bid", "bbalance", ids.bid),
    ] {
        update_balance::<DB>(
            &mut tx,
            table,
            id_column,
            balance_column,
            id,
            ids.delta,
            &ops,
        )
        .await?;
    }
    let history_sql = format!(
        "INSERT INTO tpc_history (aid, bid, tid, hamount, hdata) VALUES ({}, {}, {}, {}, {})",
        (ops.placeholder)(1),
        (ops.placeholder)(2),
        (ops.placeholder)(3),
        (ops.placeholder)(4),
        (ops.placeholder)(5),
    );
    let history_params = json!([ids.aid, ids.bid, ids.tid, ids.delta, "perfscale tpc-ab"]);
    run_query(
        &mut *tx,
        &history_sql,
        history_params.as_array().unwrap(),
        0,
        false,
        false,
        ops.row_fn,
        ops.rows_affected_fn,
    )
    .await?;
    let balance_sql = format!(
        "SELECT abalance FROM tpc_account WHERE aid = {}",
        (ops.placeholder)(1)
    );
    let balance_params = json!([ids.aid]);
    let outcome = run_query(
        &mut *tx,
        &balance_sql,
        balance_params.as_array().unwrap(),
        1,
        false,
        true,
        ops.row_fn,
        ops.rows_affected_fn,
    )
    .await?;
    let balance = outcome.data[0]["abalance"]
        .as_i64()
        .ok_or(sqlx::Error::RowNotFound)?;
    tx.commit().await?;
    Ok(balance)
}

pub(crate) async fn tpcab_action(params: &Value, ctx: &Context, step_name: &str) -> ActionOutput {
    let shape = match parse_shape(params) {
        Ok(shape) => shape,
        Err(msg) => return err(step_name, &msg),
    };
    let ids = match random_ids(ctx, shape) {
        Ok(ids) => ids,
        Err(msg) => return err(step_name, &msg),
    };
    let timeout_ms = timeout(params, DEFAULT_TX_TIMEOUT_MS);
    let (id, mut conn) = match take_conn(params, ctx) {
        Ok(pair) => pair,
        Err(msg) => return err(step_name, &msg),
    };
    if conn.per_query || conn.tx.is_some() {
        let why = if conn.per_query {
            "TPC-A/B transactions require mode: persistent"
        } else {
            "TPC-A/B cannot run inside another open transaction"
        };
        ctx.resources.put_back_db(id, conn);
        return err(step_name, why);
    }
    let driver = conn.driver;
    let target = conn.target.clone();
    drop(conn.held.take());

    // Lock-contention failures (SQLite BUSY/LOCKED, Postgres serialization /
    // deadlock, MySQL deadlock — the `deadlock` class) are retried, like
    // `pgbench --max-tries`: under sustained writes SQLite's busy handler is
    // not fair, so a writer can lose the lock for the whole `busy_timeout`
    // even with a handful of VUs. The step timeout covers every attempt.
    let max_retries = params
        .get("max_retries")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_MAX_RETRIES);
    let mut retries = 0u64;
    let started = Instant::now();
    let result = tokio::time::timeout(Duration::from_millis(timeout_ms), async {
        loop {
            let attempt = match &conn.state {
                DbState::Pool(DbPool::Pg(pool)) => run_transaction(pool, ids, pg_ops()).await,
                DbState::Pool(DbPool::My(pool)) => run_transaction(pool, ids, mysql_ops()).await,
                DbState::Pool(DbPool::Sqlite(pool)) => {
                    run_transaction(pool, ids, sqlite_ops()).await
                }
                DbState::Profile(_) => unreachable!("per-query connections were rejected above"),
            };
            match attempt {
                Err(e) if retries < max_retries && classify(&e, driver) == "deadlock" => {
                    retries += 1;
                }
                done => break done,
            }
        }
    })
    .await;
    let duration_ms = started.elapsed().as_secs_f64() * 1000.0;
    ctx.resources.put_back_db(id, conn);

    match result {
        Ok(Ok(balance)) => ActionOutput {
            value: json!({
                "aid": ids.aid,
                "bid": ids.bid,
                "tid": ids.tid,
                "delta": ids.delta,
                "abalance": balance,
                "rows_affected": 4,
                "duration_ms": duration_ms,
                "metrics": {
                    "db_query_duration": [duration_ms],
                    "db_tpcab_duration": [duration_ms],
                    "db_tpcab_transactions": 1,
                    "db_tpcab_errors": 0,
                    "db_tpcab_retries": retries,
                    "db_rows": 4,
                    "db_errors": 0,
                },
            }),
            logs: out_logs(ctx, || {
                format!(
                    "{} {target} [{id}] → TPC-A/B aid={} bid={} tid={} delta={} balance={balance} ({duration_ms:.2}ms)",
                    driver.as_str(), ids.aid, ids.bid, ids.tid, ids.delta,
                )
            }),
            success: true,
            http_sample: None,
        },
        Ok(Err(e)) => {
            let class = classify(&e, driver);
            let mut out = tx_failure(
                step_name,
                driver,
                &target,
                id,
                class,
                &error_chain(&e),
                duration_ms,
            );
            out.value["metrics"]["db_tpcab_retries"] = json!(retries);
            out
        }
        Err(_) => {
            let mut out = tx_failure(
                step_name,
                driver,
                &target,
                id,
                "timeout",
                &format!("TPC-A/B transaction TIMEOUT after {duration_ms:.2}ms"),
                duration_ms,
            );
            out.value["metrics"]["db_tpcab_retries"] = json!(retries);
            out
        }
    }
}

fn tx_failure(
    step_name: &str,
    driver: super::DbDriver,
    target: &str,
    id: &str,
    class: &str,
    detail: &str,
    duration_ms: f64,
) -> ActionOutput {
    let mut output = db_fail_ref(
        step_name,
        DbConnRef { driver, target },
        id,
        class,
        detail,
        duration_ms,
    );
    output.value["metrics"]["db_tpcab_duration"] = json!([duration_ms]);
    output.value["metrics"]["db_tpcab_transactions"] = json!(0);
    output.value["metrics"]["db_tpcab_errors"] = json!(1);
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::step::actions::execute_action;

    fn assert_duration_matches_wall(value: &Value, started: Instant) {
        let reported = value["duration_ms"].as_f64().unwrap();
        let outer_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert!(reported >= 0.0 && reported <= outer_ms, "{value}");
        assert!(reported >= outer_ms / 10.0, "{value}, outer={outer_ms}ms");
    }

    #[test]
    fn shape_validation_rejects_empty_id_spaces() {
        for (field, value) in [
            ("branches", 0),
            ("accounts_per_branch", 0),
            ("tellers_per_branch", 0),
        ] {
            let params = json!({ field: value });
            assert!(parse_shape(&params).unwrap_err().contains(field));
        }
    }

    /// Every metric a TPC-A/B step emits is declared in the `db` family with
    /// the JSON shape it is emitted in (histograms as arrays, counters as
    /// scalars), so the runner's kind validation never warns on it.
    #[tokio::test]
    async fn tpcab_metrics_match_the_db_family_declarations() {
        let ctx = Context::new();
        let connected = execute_action(
            "std/db-connect@v1",
            &json!({ "driver": "sqlite", "dsn": "sqlite::memory:" }),
            &ctx,
            "connect",
        )
        .await;
        let params = json!({
            "id": connected.value["id"].clone(),
            "branches": 1,
            "accounts_per_branch": 10,
            "tellers_per_branch": 2,
        });
        let init = execute_action("std/db-tpcab-init@v1", &params, &ctx, "init").await;
        let tx = execute_action("std/db-tpcab@v1", &params, &ctx, "tx").await;
        assert!(init.success && tx.success, "{:?} {:?}", init.logs, tx.logs);
        let catalog = crate::metrics::catalog();
        for out in [&init, &tx] {
            for (name, value) in out.value["metrics"].as_object().unwrap() {
                assert!(
                    catalog.iter().any(|(f, d)| *f == "db" && d.name == name),
                    "{name} is not declared in the db metrics family"
                );
                assert_eq!(
                    crate::metrics::kind_mismatch_warning(name, value.is_array()),
                    None,
                    "{name}"
                );
            }
        }
    }

    /// A writer holding the SQLite lock past `busy_timeout` (5s) fails the
    /// first attempt with BUSY; the retry runs after the lock is released.
    /// `max_retries: 0` restores fail-fast.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sqlite_tpcab_retries_lock_contention() {
        use sqlx::Connection as _;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("tpc.db");
        let dsn = format!("sqlite://{}?mode=rwc", file.display());
        let shape = json!({ "branches": 1, "accounts_per_branch": 10, "tellers_per_branch": 2 });
        let ctx = Context::new();
        let connected = execute_action(
            "std/db-connect@v1",
            &json!({ "driver": "sqlite", "dsn": dsn }),
            &ctx,
            "connect",
        )
        .await;
        assert!(connected.success, "{:?}", connected.logs);
        let mut params = shape.clone();
        params["id"] = connected.value["id"].clone();
        let init = execute_action("std/db-tpcab-init@v1", &params, &ctx, "init").await;
        assert!(init.success, "{:?}", init.logs);

        // Hold the write lock for 6s from another connection.
        async fn hold_lock(dsn: &str) -> tokio::task::JoinHandle<()> {
            let mut blocker = sqlx::SqliteConnection::connect(dsn).await.unwrap();
            sqlx::query("BEGIN IMMEDIATE")
                .execute(&mut blocker)
                .await
                .unwrap();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(6)).await;
                sqlx::query("COMMIT").execute(&mut blocker).await.unwrap();
            })
        }

        let release = hold_lock(&dsn).await;
        let retried = execute_action("std/db-tpcab@v1", &params, &ctx, "tx").await;
        release.await.unwrap();
        assert!(retried.success, "{:?}", retried.logs);
        assert_eq!(retried.value["metrics"]["db_tpcab_retries"], 1);
        assert_eq!(retried.value["metrics"]["db_tpcab_errors"], 0);

        let release = hold_lock(&dsn).await;
        let mut no_retry = params.clone();
        no_retry["max_retries"] = json!(0);
        let failed = execute_action("std/db-tpcab@v1", &no_retry, &ctx, "tx").await;
        release.await.unwrap();
        assert!(!failed.success);
        assert_eq!(failed.value["metrics"]["db_tpcab_errors"], 1);
        assert_eq!(failed.value["metrics"]["db_tpcab_retries"], 0);
        assert!(
            failed.logs.iter().any(|(_, l)| l.contains("deadlock")),
            "{:?}",
            failed.logs
        );
    }

    #[tokio::test]
    async fn sqlite_tpcab_initializes_and_runs_atomic_transactions() {
        let ctx = Context::new();
        let connected = execute_action(
            "std/db-connect@v1",
            &json!({ "driver": "sqlite", "dsn": "sqlite::memory:" }),
            &ctx,
            "connect",
        )
        .await;
        assert!(connected.success, "{:?}", connected.logs);
        let id = connected.value["id"].as_str().unwrap();

        let initialized = execute_action(
            "std/db-tpcab-init@v1",
            &json!({
                "id": id,
                "branches": 2,
                "accounts_per_branch": 20,
                "tellers_per_branch": 3,
            }),
            &ctx,
            "init",
        )
        .await;
        assert!(initialized.success, "{:?}", initialized.logs);
        assert_eq!(initialized.value["accounts"], 40);
        assert_eq!(initialized.value["tellers"], 6);

        for _ in 0..25 {
            let started = Instant::now();
            let output = execute_action(
                "std/db-tpcab@v1",
                &json!({
                    "id": id,
                    "branches": 2,
                    "accounts_per_branch": 20,
                    "tellers_per_branch": 3,
                }),
                &ctx,
                "transaction",
            )
            .await;
            assert!(output.success, "{:?}", output.logs);
            assert_eq!(output.value["metrics"]["db_tpcab_transactions"], 1);
            assert_eq!(output.value["rows_affected"], 4);
            assert_duration_matches_wall(&output.value, started);
            assert!(output.value["duration_ms"].as_f64().unwrap() > 0.0);
            assert_eq!(
                output.value["metrics"]["db_tpcab_duration"][0],
                output.value["duration_ms"]
            );
        }

        let history = execute_action(
            "std/db-query@v1",
            &json!({
                "id": id,
                "query": "SELECT COUNT(*) AS transactions, COALESCE(SUM(hamount), 0) AS total FROM tpc_history",
            }),
            &ctx,
            "history",
        )
        .await;
        assert!(history.success, "{:?}", history.logs);
        assert_eq!(history.value["data"][0]["transactions"], 25);

        for (table, balance) in [
            ("tpc_account", "abalance"),
            ("tpc_teller", "tbalance"),
            ("tpc_branch", "bbalance"),
        ] {
            let query = format!("SELECT COALESCE(SUM({balance}), 0) AS total FROM {table}");
            let output = execute_action(
                "std/db-query@v1",
                &json!({ "id": id, "query": query }),
                &ctx,
                "balance",
            )
            .await;
            assert!(output.success, "{:?}", output.logs);
            assert_eq!(
                output.value["data"][0]["total"], history.value["data"][0]["total"],
                "{table} must equal the history sum"
            );
        }
    }

    #[tokio::test]
    async fn sqlite_tpcab_initializes_every_row_across_insert_batches() {
        let ctx = Context::new();
        let connected = execute_action(
            "std/db-connect@v1",
            &json!({ "driver": "sqlite", "dsn": "sqlite::memory:" }),
            &ctx,
            "connect",
        )
        .await;
        assert!(connected.success, "{:?}", connected.logs);
        let id = connected.value["id"].as_str().unwrap();
        let accounts = INSERT_BATCH + 3;
        let tellers = INSERT_BATCH + 2;
        let started = Instant::now();
        let initialized = execute_action(
            "std/db-tpcab-init@v1",
            &json!({
                "id": id,
                "branches": 2,
                "accounts_per_branch": accounts,
                "tellers_per_branch": tellers,
            }),
            &ctx,
            "init",
        )
        .await;
        assert!(initialized.success, "{:?}", initialized.logs);
        assert_duration_matches_wall(&initialized.value, started);
        assert!(initialized.value["duration_ms"].as_f64().unwrap() > 0.0);
        assert_eq!(
            initialized.value["metrics"]["db_tpcab_init_duration"][0],
            initialized.value["duration_ms"]
        );

        for (table, id_column, per_branch) in [
            ("tpc_account", "aid", accounts),
            ("tpc_teller", "tid", tellers),
        ] {
            let output = execute_action(
                "std/db-query@v1",
                &json!({
                    "id": id,
                    "query": format!(
                        "SELECT COUNT(*) AS rows, COUNT(DISTINCT {id_column}) AS ids, MIN({id_column}) AS first, MAX({id_column}) AS last FROM {table}"
                    ),
                }),
                &ctx,
                "verify batches",
            )
            .await;
            assert!(output.success, "{table}: {:?}", output.logs);
            let expected = per_branch * 2;
            assert_eq!(output.value["data"][0]["rows"], expected, "{table}");
            assert_eq!(output.value["data"][0]["ids"], expected, "{table}");
            assert_eq!(output.value["data"][0]["first"], 1, "{table}");
            assert_eq!(output.value["data"][0]["last"], expected, "{table}");
        }
    }

    #[test]
    fn timeout_defaults_and_overrides_are_preserved() {
        assert_eq!(timeout(&json!({}), DEFAULT_TX_TIMEOUT_MS), 30_000);
        assert_eq!(timeout(&json!({}), DEFAULT_INIT_TIMEOUT_MS), 300_000);
        assert_eq!(timeout(&json!({ "timeout_ms": 42 }), 30_000), 42);
        assert_eq!(timeout(&json!({ "timeout_ms": "84" }), 30_000), 84);
    }

    #[test]
    fn generated_shapes_and_insert_batches_stay_in_range() {
        let mut state = 0x51a7e_u64;
        for _ in 0..1_000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let shape = TpcShape {
                branches: state % 7 + 1,
                accounts_per_branch: state % 31 + 1,
                tellers_per_branch: state % 11 + 1,
            };
            let parsed = parse_shape(&json!({
                "branches": shape.branches,
                "accounts_per_branch": shape.accounts_per_branch,
                "tellers_per_branch": shape.tellers_per_branch,
            }))
            .unwrap();
            assert!(parsed.branches * parsed.accounts_per_branch <= i64::MAX as u64);
            assert!(parsed.branches * parsed.tellers_per_branch <= i64::MAX as u64);
            let ids = random_ids(&Context::new(), parsed).unwrap();
            assert!(ids.aid > 0 && ids.bid > 0 && ids.tid > 0);
            assert!(ids.delta >= 1 && ids.delta <= 1_000);
            assert!(ids.bid as u64 <= parsed.branches);
            assert!(ids.aid as u64 <= parsed.branches * parsed.accounts_per_branch);
            assert!(ids.tid as u64 <= parsed.branches * parsed.tellers_per_branch);
            assert_eq!(
                (ids.aid - 1) / parsed.accounts_per_branch as i64,
                ids.bid - 1
            );
            assert_eq!(
                (ids.tid - 1) / parsed.tellers_per_branch as i64,
                ids.bid - 1
            );
        }

        for (rows, columns) in [(1, 3), (2, 4), (1_000, 4)] {
            let sql = insert_sql(
                "INSERT INTO tpc_account VALUES",
                rows,
                columns,
                pg_placeholder,
            );
            let expected = (1..=(rows as usize) * columns)
                .map(|index| format!("${index}"))
                .collect::<Vec<_>>();
            for placeholder in expected {
                assert!(sql.contains(&placeholder), "missing {placeholder}: {sql}");
            }
            assert!(!sql.ends_with(','));
            assert!(insert_sql("INSERT", rows, columns, question_placeholder).contains('?'));
        }
    }

    async fn server_tpcab_flow(driver: &str, dsn: &str) {
        let ctx = Context::new();
        let connected = execute_action(
            "std/db-connect@v1",
            &json!({ "driver": driver, "dsn": dsn, "tls": false }),
            &ctx,
            "connect",
        )
        .await;
        assert!(connected.success, "{:?}", connected.logs);
        let id = connected.value["id"].as_str().unwrap();
        let initialized = execute_action(
            "std/db-tpcab-init@v1",
            &json!({
                "id": id,
                "branches": 2,
                "accounts_per_branch": 20,
                "tellers_per_branch": 3,
                "drop_existing": true,
            }),
            &ctx,
            "init",
        )
        .await;
        assert!(initialized.success, "{:?}", initialized.logs);
        let output = execute_action(
            "std/db-tpcab@v1",
            &json!({
                "id": id,
                "branches": 2,
                "accounts_per_branch": 20,
                "tellers_per_branch": 3,
            }),
            &ctx,
            "transaction",
        )
        .await;
        assert!(output.success, "{:?}", output.logs);
        assert_eq!(output.value["rows_affected"], 4);
    }

    #[tokio::test]
    async fn postgres_tpcab_gated() {
        let Ok(dsn) = std::env::var("PERFSCALE_TEST_PG_DSN") else {
            eprintln!("skipped: PERFSCALE_TEST_PG_DSN not set");
            return;
        };
        server_tpcab_flow("postgres", &dsn).await;
    }

    #[tokio::test]
    async fn mysql_tpcab_gated() {
        let Ok(dsn) = std::env::var("PERFSCALE_TEST_MYSQL_DSN") else {
            eprintln!("skipped: PERFSCALE_TEST_MYSQL_DSN not set");
            return;
        };
        server_tpcab_flow("mysql", &dsn).await;
    }

    #[test]
    fn random_ids_prefer_the_vu_home_branch() {
        let mut ctx = Context::new();
        ctx.run_seed = Some(0x85);
        ctx.set_vu_id(2);
        let shape = TpcShape {
            branches: 3,
            accounts_per_branch: 30,
            tellers_per_branch: 10,
        };
        let home = (0..500)
            .filter(|_| random_ids(&ctx, shape).unwrap().bid == 2)
            .count();
        assert!(home > 350, "85% home-branch choice regressed: {home}/500");
        assert!(home < 490, "remote branch choice disappeared: {home}/500");
    }

    #[tokio::test]
    async fn tpcab_init_rejects_an_open_transaction() {
        let ctx = Context::new();
        let connected = execute_action(
            "std/db-connect@v1",
            &json!({ "driver": "sqlite", "dsn": "sqlite::memory:" }),
            &ctx,
            "connect",
        )
        .await;
        assert!(connected.success, "{:?}", connected.logs);
        let id = connected.value["id"].as_str().unwrap();
        let begun = execute_action("std/db-tx-begin@v1", &json!({ "id": id }), &ctx, "begin").await;
        assert!(begun.success, "{:?}", begun.logs);
        let initialized =
            execute_action("std/db-tpcab-init@v1", &json!({ "id": id }), &ctx, "init").await;
        assert!(!initialized.success);
        assert!(initialized.logs[0].1.contains("open transaction"));
    }

    #[tokio::test]
    async fn tpcab_rejects_per_query_connections() {
        let ctx = Context::new();
        let connected = execute_action(
            "std/db-connect@v1",
            &json!({
                "driver": "sqlite",
                "dsn": "sqlite::memory:",
                "mode": "per-query",
            }),
            &ctx,
            "connect",
        )
        .await;
        let output = execute_action(
            "std/db-tpcab@v1",
            &json!({ "id": connected.value["id"] }),
            &ctx,
            "transaction",
        )
        .await;
        assert!(!output.success);
        assert!(output.logs[0].1.contains("mode: persistent"));
    }
}
