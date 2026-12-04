//! Read-only provider history. Refund/dispute amounts belong to payments and are
//! not subtracted from invoice balances: Stripe permits shared payment allocations.
use super::builtin_transport::{field, safe_id, Provider, Providers};
use anyhow::{ensure, Result};
use reqwest::Method;
use serde_json::{json, Value};
impl Providers {
    pub async fn payment_history(&self, provider: Provider, invoice: &Value) -> Result<Value> {
        if provider != Provider::Stripe {
            return Ok(
                json!({"supported":false,"message":"Detailed Mercury refund and dispute history is not exposed by this integration. Review it with Mercury.","observed_at":crate::clock::unix_seconds()}),
            );
        }
        let id = field(invoice, "id")?;
        let customer = field(invoice, "customer")?;
        let currency = field(invoice, "currency")?;
        let payments = self
            .list_history("/invoice_payments", "invoice", id)
            .await?;
        let mut history = Vec::new();
        for payment in payments {
            ensure!(
                payment["invoice"] == id
                    && payment["currency"] == currency
                    && payment["livemode"] == self.live,
                "Payment binding mismatch"
            );
            let mut item = json!({"id":payment["id"],"status":payment["status"],"amount_paid_cents":payment["amount_paid"],"amount_requested_cents":payment["amount_requested"],"created_at":payment["created"],"type":payment["payment"]["type"],"refunds":[],"disputes":[]});
            let charge_id = match payment["payment"]["type"].as_str() {
                Some("payment_intent") => {
                    let pi = field(&payment["payment"], "payment_intent")?;
                    safe_id(pi)?;
                    let intent = self
                        .stripe(Method::GET, &format!("/payment_intents/{pi}"), "", &[])
                        .await?;
                    ensure!(
                        intent["customer"] == customer && intent["currency"] == currency,
                        "Payment customer mismatch"
                    );
                    intent["latest_charge"].as_str().map(str::to_owned)
                }
                Some("charge") => payment["payment"]["charge"].as_str().map(str::to_owned),
                _ => {
                    item["detail_note"] =
                        json!("Payment recorded by the provider; card-level details unavailable");
                    None
                }
            };
            if let Some(charge_id) = charge_id {
                safe_id(&charge_id)?;
                let charge = self
                    .stripe(Method::GET, &format!("/charges/{charge_id}"), "", &[])
                    .await?;
                ensure!(
                    charge["customer"] == customer && charge["currency"] == currency,
                    "Charge customer mismatch"
                );
                item["charge_amount_cents"] = charge["amount"].clone();
                item["charge_refunded_cents"] = charge["amount_refunded"].clone();
                item["disputed"] = charge["disputed"].clone();
                item["detail_note"]=json!("Refunds and disputes below apply to this payment. A payment may cover more than one invoice; these amounts do not change the invoice balance shown above.");
                let refunds = self.list_history("/refunds", "charge", &charge_id).await?;
                let disputes = self.list_history("/disputes", "charge", &charge_id).await?;
                item["refunds"] = json!(project_adjustments(&refunds, &charge_id, currency)?);
                item["disputes"] = json!(project_adjustments(&disputes, &charge_id, currency)?);
            }
            history.push(item);
        }
        Ok(
            json!({"supported":true,"currency":currency.to_ascii_uppercase(),"invoice_status":invoice["status"],"amount_paid_cents":invoice["amount_paid"],"amount_remaining_cents":invoice["amount_remaining"],"total_cents":invoice["total"],"payments":history,"observed_at":crate::clock::unix_seconds()}),
        )
    }
}
fn project_adjustments(values: &[Value], charge: &str, currency: &str) -> Result<Vec<Value>> {
    values.iter().map(|v| {ensure!(v["charge"]==charge&&v["currency"]==currency,"Adjustment binding mismatch");ensure!(v["amount"].as_i64().is_some_and(|n|n>=0),"Invalid adjustment amount");Ok(json!({"id":v["id"],"amount_cents":v["amount"],"status":v["status"],"created_at":v["created"],"reason":v["reason"]}))}).collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn adjustments_are_bound_and_preserve_pending_status() {
        let row = json!({"id":"re_test","charge":"ch_test","currency":"usd","amount":125,"status":"pending","created":1,"reason":"requested_by_customer","metadata":{"private":"hidden"}});
        let values = project_adjustments(std::slice::from_ref(&row), "ch_test", "usd").unwrap();
        assert_eq!(values[0]["status"], "pending");
        assert!(values[0].get("metadata").is_none());
        assert!(project_adjustments(std::slice::from_ref(&row), "ch_other", "usd").is_err());
        assert!(project_adjustments(&[row], "ch_test", "jpy").is_err());
    }
}

impl Providers {
    pub(super) async fn reconciliation_activity(
        &self,
        from: i64,
        until: i64,
    ) -> Result<Vec<Value>> {
        ensure!(!self.live, "Stripe test mode is required");
        let transactions = self
            .reconciliation_list(
                "/balance_transactions",
                &[
                    ("created[gte]".into(), from.to_string()),
                    ("created[lt]".into(), until.to_string()),
                    ("expand[]".into(), "data.source".into()),
                ],
            )
            .await?;
        let mut rows = Vec::new();
        for transaction in transactions {
            let id = field(&transaction, "id")?;
            let source = &transaction["source"];
            let source_id = source.as_str().or_else(|| source["id"].as_str());
            let amount = transaction["amount"]
                .as_i64()
                .ok_or_else(|| anyhow::anyhow!("Missing Stripe amount"))?;
            let fee = transaction["fee"]
                .as_i64()
                .ok_or_else(|| anyhow::anyhow!("Missing Stripe fee"))?;
            ensure!(
                amount
                    .checked_sub(fee)
                    .is_some_and(|net| transaction["net"].as_i64() == Some(net)),
                "Invalid Stripe net amount"
            );
            let currency = field(&transaction, "currency")?.to_ascii_uppercase();
            let kind = match transaction["reporting_category"].as_str() {
                Some("charge") => "payment",
                Some("refund") => "refund",
                Some("payout") => "payout",
                Some("fee" | "network_cost") => "fee",
                Some("payout_reversal") => "payout_reversal",
                _ => "other",
            };
            ensure!(source["livemode"] != true, "Stripe returned live activity");
            let reference =
                if kind == "payment" {
                    if let Some(intent) = source["payment_intent"].as_str() {
                        safe_id(intent)?;
                        let matches = self
                            .reconciliation_list(
                                "/invoice_payments",
                                &[
                                    ("payment[type]".into(), "payment_intent".into()),
                                    ("payment[payment_intent]".into(), intent.into()),
                                    ("status".into(), "paid".into()),
                                ],
                            )
                            .await?;
                        ensure!(
                            matches.iter().all(|p| p["livemode"] == false
                                && p["payment"]["payment_intent"] == intent),
                            "Stripe invoice payment binding mismatch"
                        );
                        // One journal posting covers the full invoice. Don't guess a
                        // match for shared or cross-currency payment allocations.
                        match matches.as_slice() {
                            [payment]
                                if payment["amount_paid"] == amount
                                    && payment["currency"] == transaction["currency"] =>
                            {
                                payment["invoice"].as_str()
                            }
                            _ => None,
                        }
                        .map(str::to_owned)
                    } else {
                        None
                    }
                } else {
                    source_id.map(str::to_owned)
                };
            rows.push(
                json!({"id":id,"kind":kind,"reference":reference,"provider_source":source_id,
                "currency":currency,"amount":amount,"created":transaction["created"]}),
            );
            if fee != 0 {
                rows.push(json!({"id":id,"kind":"fee","reference":id,"provider_source":source_id,
                    "currency":currency,"amount":fee.checked_neg().ok_or_else(|| anyhow::anyhow!("Invalid Stripe fee"))?,
                    "fee_component":true,"standalone_fee":kind == "fee"}));
            }
        }
        Ok(rows)
    }

    async fn reconciliation_list(
        &self,
        path: &str,
        filters: &[(String, String)],
    ) -> Result<Vec<Value>> {
        let mut rows = Vec::new();
        let mut cursor = None::<String>;
        for _ in 0..10 {
            let mut query = filters.to_vec();
            query.push(("limit".into(), "100".into()));
            if let Some(id) = &cursor {
                query.push(("starting_after".into(), id.clone()));
            }
            let page = self.stripe(Method::GET, path, "", &query).await?;
            let data = page["data"]
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("Invalid Stripe list"))?;
            rows.extend(data.iter().cloned());
            if page["has_more"] == false {
                return Ok(rows);
            }
            ensure!(page["has_more"] == true, "Invalid Stripe pagination");
            let next = field(
                data.last()
                    .ok_or_else(|| anyhow::anyhow!("Incomplete Stripe list"))?,
                "id",
            )?;
            ensure!(cursor.as_deref() != Some(next), "Stripe pagination stalled");
            cursor = Some(next.to_owned());
        }
        Err(
            dog_core::DogError::bad_request("Too much Stripe activity. Choose a shorter period.")
                .into_anyhow(),
        )
    }
}
