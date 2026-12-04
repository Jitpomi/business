//! Read-only comparison of test payment-provider activity and journal clearing entries.
use crate::billing::{
    billing_schema::quoted,
    engine::{number, string, Engine},
};
use anyhow::{ensure, Result};
use dog_core::DogError;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

impl Engine {
    pub(crate) async fn payment_reconciliation(&self, data: &Value) -> Result<Value> {
        ensure!(
            self.runtime.sandbox,
            DogError::forbidden("Payment reconciliation is available in the sandbox only")
                .into_anyhow()
        );
        let (from, through) = (number(data, "from")?, number(data, "through")?);
        ensure!(
            (0..=i64::from(i32::MAX)).contains(&through)
                && (0..=through).contains(&from)
                && through - from < 93,
            DogError::bad_request("Choose a reconciliation period of up to 93 days").into_anyhow()
        );
        let (plugin, provider, provider_name) = reconciliation_provider(&self.runtime)?;
        let scope = self.prefix();
        let invoices = format!(
            "{scope} (merchant:$t,customer:$c) isa bill_account;(customer:$c,plan:$p) isa bill_plan_owner;             (plan:$p,invoice:$i) isa bill_invoice_owner;$i has bill_provider {};",
            quoted(plugin),
        );
        let payments = self
            .read(format!(
                "{invoices} fetch {{'id':$i.bill_key,'reference':$i.bill_external_id}};"
            ))
            .await?;
        let refunds = self.read(format!(
            "{invoices} (invoice:$i,request:$r) isa commerce_refund_owner;             $r has cx_refund_status 'succeeded',has cx_external $external;             fetch {{'id':$r.cx_id,'reference':$external}};"
        )).await?;
        let mut bindings = HashMap::new();
        for (kind, records) in [("payment", payments), ("refund", refunds)] {
            for record in records {
                let reference = string(&record, "reference")?;
                if !reference.is_empty() {
                    let source = format!("billing:{kind}:{}", string(&record, "id")?);
                    ensure!(
                        bindings
                            .insert((kind.to_owned(), reference.to_owned()), source)
                            .is_none(),
                        "Ambiguous provider activity reference"
                    );
                }
            }
        }
        let activity = tokio::time::timeout(
            std::time::Duration::from_secs(18),
            provider.reconciliation_activity(from * 86_400, (through + 1) * 86_400),
        )
        .await
        .map_err(|_| {
            DogError::unavailable("The payment provider took too long. Try a shorter period.")
                .into_anyhow()
        })??;

        let stored = self.read(format!(
            "{scope} (company:$t,posting:$j) isa journal_owner;             fetch {{'entry':$j.journal_payload}};"
        )).await?;
        self.require_access().await?;
        let journal = stored
            .into_iter()
            .map(|row| Ok(serde_json::from_str(string(&row, "entry")?)?))
            .collect::<Result<Vec<Value>>>()?;
        let rows = compare(plugin, activity, &journal, &bindings, from, through)?;
        Ok(json!({"through":through,"provider":provider_name,"rows":rows}))
    }
}

fn reconciliation_provider(
    runtime: &super::TenantRuntime,
) -> Result<(
    &str,
    std::sync::Arc<dyn super::FinancialPlugin>,
    &'static str,
)> {
    let id = runtime.default_financial.as_deref().ok_or_else(|| {
        DogError::conflict("Choose a default payment provider in Connections to run this report.")
            .into_anyhow()
    })?;
    let provider = runtime.financial(id)?;
    let name = provider.reconciliation_name().ok_or_else(|| {
        DogError::conflict("Payment reconciliation is unavailable for your selected provider.")
            .into_anyhow()
    })?;
    Ok((id, provider, name))
}

fn compare(
    plugin: &str,
    activity: Vec<Value>,
    journal: &[Value],
    bindings: &HashMap<(String, String), String>,
    from: i64,
    through: i64,
) -> Result<Vec<Value>> {
    let fee_prefix = format!("billing:{plugin}-fee:");
    let payout_prefix = format!("billing:{plugin}-payout:");
    let bound_sources: HashSet<_> = bindings.values().map(String::as_str).collect();
    let mut postings = BTreeMap::new();
    for entry in journal {
        let source = string(entry, "source")?;
        if !bound_sources.contains(source)
            && !source.starts_with(&fee_prefix)
            && !source.starts_with(&payout_prefix)
        {
            continue;
        }
        let clearing = entry["lines"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("Invalid journal lines"))?
            .iter()
            .filter(|line| line["account"] == "billing:processor-clearing")
            .try_fold(0_i128, |sum, line| {
                let amount = i128::from(
                    line["amount_minor"]
                        .as_u64()
                        .ok_or_else(|| anyhow::anyhow!("Invalid clearing amount"))?,
                );
                match line["side"].as_str() {
                    Some("debit") => Ok(sum + amount),
                    Some("credit") => Ok(sum - amount),
                    _ => anyhow::bail!("Invalid clearing side"),
                }
            })?;
        ensure!(
            postings
                .insert(
                    source.to_owned(),
                    (string(entry, "currency")?, number(entry, "day")?, clearing)
                )
                .is_none(),
            "Duplicate journal source"
        );
    }

    let mut groups = BTreeMap::<_, Vec<Value>>::new();
    let mut output = Vec::new();
    let mut seen = HashSet::new();
    for row in activity {
        let id = string(&row, "id")?;
        let kind = string(&row, "kind")?;
        ensure!(
            seen.insert((
                id.to_owned(),
                row["fee_component"].as_bool().unwrap_or(false)
            )),
            "Duplicate provider activity"
        );
        let reference = row["reference"].as_str();
        let key = match (kind, reference) {
            // These sources identify fee and payout clearing postings by
            // provider transaction ID. This report does not create the postings itself.
            ("fee", _) if row["fee_component"] == true && row["standalone_fee"] == true => {
                Some(format!("{fee_prefix}{id}:component"))
            }
            ("fee", _) => Some(format!("{fee_prefix}{id}")),
            ("payout", Some(reference)) => Some(format!("{payout_prefix}{reference}")),
            ("payout_reversal", _) => Some(format!("{payout_prefix}reversal:{id}")),
            ("payment" | "refund", Some(reference)) => bindings
                .get(&(kind.to_owned(), reference.to_owned()))
                .cloned(),
            _ => None,
        };
        if let Some(key) = key {
            groups.entry(key).or_default().push(row);
        } else {
            let status = if kind == "other" {
                "other_activity"
            } else {
                "unlinked_provider_activity"
            };
            output.push(result(&[row], "", None, status)?);
        }
    }

    for (source, rows) in groups {
        let currency = string(&rows[0], "currency")?;
        let posting = postings.remove(&source);
        if rows.iter().any(|row| row["currency"] != currency) {
            for (index, row) in rows.into_iter().enumerate() {
                output.push(result(
                    &[row],
                    &source,
                    (index == 0).then_some(posting).flatten(),
                    "currency_mismatch",
                )?);
            }
            continue;
        }
        let amount = provider_amount(&rows)?;
        let status = match posting {
            None => "missing_journal",
            Some((code, _, _)) if code != currency => "currency_mismatch",
            Some((_, _, value)) if value != amount => "amount_mismatch",
            Some((_, day, _)) if !(from..=through).contains(&day) => "journal_outside_period",
            Some(_) => "matched",
        };
        output.push(result(&rows, &source, posting, status)?);
    }
    for (source, (currency, day, amount)) in postings {
        if (from..=through).contains(&day) {
            output.push(
                json!({"kind":"journal","provider_ids":"","provider_sources":"","currency":currency,
                "provider_minor":null,"journal_minor":amount.to_string(),"journal_source":source,
                "journal_currency":currency,"status":"missing_provider","journal_day":day}),
            );
        }
    }
    Ok(output)
}

fn provider_amount(rows: &[Value]) -> Result<i128> {
    rows.iter().try_fold(0_i128, |sum, row| {
        Ok(sum + i128::from(number(row, "amount")?))
    })
}

fn result(
    rows: &[Value],
    source: &str,
    posting: Option<(&str, i64, i128)>,
    status: &str,
) -> Result<Value> {
    let list = |field: &str| {
        rows.iter()
            .filter_map(|row| row[field].as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let amount = provider_amount(rows)?;
    Ok(
        json!({"kind":rows[0]["kind"],"provider_ids":list("id"),"provider_sources":list("provider_source"),
        "currency":rows[0]["currency"],"provider_minor":amount.to_string(),
        "journal_source":source,"journal_currency":posting.map(|p| p.0),
        "journal_day":posting.map(|p| p.1),"journal_minor":posting.map(|p| p.2.to_string()),"status":status}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconciliation_uses_the_configured_provider_without_fallback() -> Result<()> {
        use crate::plugins::{
            builtin_transport::{Provider, Providers},
            BuiltinFinancial,
        };
        use std::sync::Arc;
        let mut runtime = crate::finance::TenantRuntime::new("test".into(), true);
        for (id, provider) in [
            ("card-processor", Provider::Stripe),
            ("bank", Provider::Mercury),
        ] {
            runtime.register(
                id,
                Arc::new(BuiltinFinancial {
                    provider,
                    transport: Providers::connected(false, None, None, None, None)?,
                    webhook_secret: None,
                }),
            )?;
        }
        assert!(reconciliation_provider(&runtime).is_err());
        runtime.default_financial = Some("bank".into());
        let error = reconciliation_provider(&runtime)
            .err()
            .expect("Mercury is not supported");
        assert!(error
            .to_string()
            .contains("unavailable for your selected provider"));
        runtime.default_financial = Some("card-processor".into());
        let (id, _, name) = reconciliation_provider(&runtime)?;
        assert_eq!((id, name), ("card-processor", "Stripe"));
        Ok(())
    }

    #[test]
    fn matches_signed_clearing_by_reference_and_keeps_exceptions() {
        let tx = |id, kind, reference, amount| json!({"id":id,"kind":kind,"reference":reference,"currency":"USD","amount":amount});
        let posting = |source, day, side, amount| {
            json!({"source":source,"currency":"USD","day":day,
                "lines":[{"account":"billing:processor-clearing","side":side,"amount_minor":amount}]})
        };
        let bindings = HashMap::from([
            (
                ("payment".into(), "in_test".into()),
                "billing:payment:local".into(),
            ),
            (
                ("refund".into(), "re_test".into()),
                "billing:refund:local".into(),
            ),
            (
                ("payment".into(), "in_no_charge".into()),
                "billing:payment:missing".into(),
            ),
        ]);
        let rows = compare(
            "stripe",
            vec![
                tx("txn_charge", "payment", "in_test", 100),
                tx("txn_refund", "refund", "re_test", -50),
                tx("txn_payout", "payout", "po_test", -20),
                {
                    let mut fee = tx("txn_charge", "fee", "txn_charge", -30);
                    fee["fee_component"] = json!(true);
                    fee
                },
                tx("txn_foreign", "payment", "in_unknown", 100),
            ],
            &[
                posting("billing:payment:local", 1, "debit", 100),
                posting("billing:refund:local", 1, "credit", 50),
                posting("billing:stripe-payout:po_test", 1, "credit", 21),
                posting("billing:payment:missing", 1, "debit", 100),
            ],
            &bindings,
            1,
            1,
        )
        .unwrap();
        let status = |id: &str| {
            rows.iter().find(|row| row["provider_ids"] == id).unwrap()["status"]
                .as_str()
                .unwrap()
        };
        assert!(rows.iter().any(|row| row["provider_ids"] == "txn_charge"
            && row["kind"] == "payment"
            && row["status"] == "matched"));
        assert!(rows.iter().any(|row| row["provider_ids"] == "txn_charge"
            && row["kind"] == "fee"
            && row["status"] == "missing_journal"));
        assert_eq!(status("txn_refund"), "matched");
        assert_eq!(status("txn_payout"), "amount_mismatch");
        assert_eq!(status("txn_foreign"), "unlinked_provider_activity");
        assert!(rows.iter().any(|row| row["status"] == "missing_provider"
            && row["journal_source"] == "billing:payment:missing"));
    }
}
