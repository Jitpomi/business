//! Tenant-owned journal persistence. Journal entries are append-only.
use super::ledger::{AccountClass, Balance, Ledger, LedgerError, Line, Posting, Side};
use crate::{billing::billing_schema::quoted, typedb::TypeDBState};
use anyhow::{ensure, Result};
use dog_core::DogError;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(crate) async fn operation(
    state: &TypeDBState,
    tenant: &str,
    actor: &str,
    action: &str,
    data: &Value,
) -> Result<Value> {
    let scope = format!(
        "match $t isa tenant,has tenant_id {},has status 'active';$actor isa person,has identity_id {};let $allowed=role_at_least($actor,$t,'owner',{});$allowed==true;",
        quoted(tenant), quoted(actor), crate::clock::native_utc()
    );
    let authorized =
        crate::storage::read(state, &format!("{scope} fetch {{'id':$t.tenant_id}};")).await?;
    ensure!(
        authorized.len() == 1,
        DogError::forbidden("Accounting access requires a company owner").into_anyhow()
    );
    if action == "journal_post" {
        return post(state, &scope, tenant, actor, data).await;
    }

    let through = day(data, "through")?;
    let start = if action == "journal_profit_and_loss" {
        day(data, "from")?
    } else {
        i32::MIN
    };
    ensure!(start <= through, invalid("Invalid report period"));
    let mut ledger = Ledger::default();
    let rows = crate::storage::read(state, &format!(
        "{scope} (company:$t,posting:$j) isa journal_owner;$j has journal_day $day;$day >= {start};$day <= {through}; fetch {{'entry':$j.journal_payload}};"
    )).await?;
    for row in rows {
        let payload: Value = serde_json::from_str(
            row["entry"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("Invalid stored journal entry"))?,
        )?;
        let posting = decode(&payload, &mut ledger)?;
        ledger.post(posting).map_err(ledger_error)?;
    }
    let balances = match action {
        "journal_profit_and_loss" => ledger.profit_and_loss(start, through),
        "journal_balance_sheet" => ledger.balance_sheet(through),
        _ => ledger.trial_balance(through),
    }
    .map_err(ledger_error)?;
    Ok(json!({"through":through,"rows":balances.into_iter().map(balance_json).collect::<Vec<_>>()}))
}

async fn post(
    state: &TypeDBState,
    scope: &str,
    tenant: &str,
    actor: &str,
    data: &Value,
) -> Result<Value> {
    let entry = &data["entry"];
    let mut ledger = Ledger::default();
    let posting = decode(entry, &mut ledger)?;
    ledger.post(posting.clone()).map_err(ledger_error)?;
    let key = format!("{}:{tenant}{}", tenant.len(), posting.source);
    let existing = || {
        format!(
        "{scope} (company:$t,posting:$j) isa journal_owner;$j has journal_key {};fetch {{'entry':$j.journal_payload}};",
        quoted(&key)
    )
    };
    ensure!(
        !posting.source.starts_with("billing:")
            && !posting
                .lines
                .iter()
                .any(|line| line.account.starts_with("billing:")
                    || line.account.starts_with("report:")),
        invalid("These sources and accounts are reserved for Business billing")
    );
    let stages = posting_stages(entry, tenant, actor, 0)?;
    let query = format!(
        "{scope} not {{$existing isa journal_posting,has journal_key {};}}; select $t; distinct; {stages} fetch {{'source':$journal0.journal_source}};",
        quoted(&key)
    );
    match crate::storage::write(state, &query).await {
        Ok(_) => Ok(json!({"source":posting.source,"created":true})),
        Err(error) => {
            let rows = crate::storage::read(state, &existing()).await?;
            let Some(prior) = rows.first().and_then(|row| row["entry"].as_str()) else {
                return Err(error);
            };
            let prior: Value = serde_json::from_str(prior)?;
            ensure!(
                &prior == entry,
                DogError::conflict("This journal source already has a different posting")
                    .into_anyhow()
            );
            Ok(json!({"source":posting.source,"created":false}))
        }
    }
}

/// Validated stages composable with a server-owned business write. The caller
/// must fence the source against replay in the same transaction.
pub(crate) fn posting_stages(
    entry: &Value,
    tenant: &str,
    actor: &str,
    slot: usize,
) -> Result<String> {
    let mut ledger = Ledger::default();
    let posting = decode(entry, &mut ledger)?;
    ledger.post(posting.clone()).map_err(ledger_error)?;
    let payload = serde_json::to_string(entry)?;
    ensure!(payload.len() <= 8192, invalid("Journal entry is too large"));
    let key = format!("{}:{tenant}{}", tenant.len(), posting.source);
    let accounts: BTreeMap<&str, &str> = entry["lines"]
        .as_array()
        .expect("validated lines")
        .iter()
        .map(|line| {
            (
                line["account"].as_str().expect("validated account"),
                line["class"].as_str().expect("validated class"),
            )
        })
        .collect();
    let mut chart = String::new();
    for (index, (account, class)) in accounts.into_iter().enumerate() {
        let account_key = quoted(&format!("{}:{tenant}{account}", tenant.len()));
        let class = quoted(class);
        chart.push_str(&format!(
            "put $account{slot}_{index} isa journal_account,has journal_account_key {account_key},has journal_account_class {class}; (company:$t,account:$account{slot}_{index}) isa journal_account_owner;"
        ));
    }

    Ok(format!(
        "{chart} insert $journal{slot} isa journal_posting,has journal_key {},has journal_source {},has journal_payload {},has journal_day {},has journal_actor {},has journal_recorded_at {}; (company:$t,posting:$journal{slot}) isa journal_owner;",
        quoted(&key), quoted(&posting.source), quoted(&payload), posting.day, quoted(actor), crate::clock::native_utc()
    ))
}

fn decode(entry: &Value, ledger: &mut Ledger) -> Result<Posting> {
    let lines = entry["lines"]
        .as_array()
        .filter(|lines| (2..=40).contains(&lines.len()))
        .ok_or_else(|| invalid("Provide between 2 and 40 journal lines"))?;
    let lines = lines
        .iter()
        .map(|line| {
            let account = text(line, "account", 80)?.to_owned();
            let class = match line["class"].as_str() {
                Some("asset") => AccountClass::Asset,
                Some("liability") => AccountClass::Liability,
                Some("equity") => AccountClass::Equity,
                Some("income") => AccountClass::Income,
                Some("expense") => AccountClass::Expense,
                _ => return Err(invalid("Unknown account class")),
            };
            ledger
                .register_account(account.clone(), class)
                .map_err(ledger_error)?;
            let side = match line["side"].as_str() {
                Some("debit") => Side::Debit,
                Some("credit") => Side::Credit,
                _ => return Err(invalid("Select debit or credit")),
            };
            let amount_minor = line["amount_minor"]
                .as_u64()
                .ok_or_else(|| invalid("Use a nonnegative integer minor-unit amount"))?;
            Ok(Line {
                account,
                side,
                amount_minor,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Posting {
        source: text(entry, "source", 200)?.to_owned(),
        day: day(entry, "day")?,
        currency: text(entry, "currency", 3)?.to_owned(),
        lines,
    })
}

fn text<'a>(data: &'a Value, key: &str, max: usize) -> Result<&'a str> {
    data[key]
        .as_str()
        .filter(|value| {
            !value.trim().is_empty() && value.len() <= max && !value.chars().any(char::is_control)
        })
        .ok_or_else(|| invalid("Invalid journal field"))
}
fn day(value: &Value, field: &str) -> Result<i32> {
    value[field]
        .as_i64()
        .and_then(|value| i32::try_from(value).ok())
        .ok_or_else(|| invalid("Use an accounting day as a Unix day number"))
}
fn balance_json(row: Balance) -> Value {
    let class = match row.class {
        AccountClass::Asset => "asset",
        AccountClass::Liability => "liability",
        AccountClass::Equity => "equity",
        AccountClass::Income => "income",
        AccountClass::Expense => "expense",
    };
    json!({"account":row.account,"class":class,"currency":row.currency,"debit_minor":row.debit_minor.to_string(),"credit_minor":row.credit_minor.to_string(),"debit_balance_minor":row.debit_minor.saturating_sub(row.credit_minor).to_string(),"credit_balance_minor":row.credit_minor.saturating_sub(row.debit_minor).to_string()})
}
fn invalid(message: &str) -> anyhow::Error {
    DogError::bad_request(message).into_anyhow()
}
fn ledger_error(error: LedgerError) -> anyhow::Error {
    match error {
        LedgerError::Unbalanced => invalid("Journal debits and credits must balance"),
        LedgerError::AccountClassConflict => invalid("An account cannot have multiple classes"),
        _ => invalid("Invalid accounting entry or report"),
    }
}
