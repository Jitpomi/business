//! Accounting entries composed into the invoice observation transaction.
use super::journal::posting_stages;
use crate::billing::{
    billing_schema::quoted,
    engine::{number, string, Engine},
};
use anyhow::{ensure, Result};
use serde_json::{json, Value};

impl Engine {
    pub(crate) async fn refund_journal(
        &self,
        refund_scope: &str,
        request: &str,
        amount: i64,
        currency: &str,
    ) -> Result<(String, String)> {
        if !self.runtime.sandbox {
            return Ok(Default::default());
        }
        let source = format!("billing:refund:{request}");
        let key = quoted(&format!(
            "{}:{}{source}",
            self.merchant.len(),
            self.merchant
        ));
        let rows = self.read(format!(
            r#"{refund_scope} $p has bill_tax $tax;$i has bill_key $id;
            let $payment_source = "billing:payment:" + $id;
            (company:$t,posting:$paid) isa journal_owner;$paid has journal_source == $payment_source;
            not {{$journal_existing isa journal_posting,has journal_key {key};}};
            fetch {{"total":$i.bill_amount,"tax":$tax,"prior":[match (invoice:$i,request:$prior) isa commerce_refund_owner;$prior has cx_refund_status "succeeded";fetch {{"amount":$prior.cx_amount}};]}};"#
        )).await?;
        let row = match rows.as_slice() {
            [] => return Ok(Default::default()),
            [row] => row,
            _ => anyhow::bail!("Ambiguous refund accounting source"),
        };
        let prior = row["prior"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("Invalid prior refunds"))?
            .iter()
            .try_fold(0_i64, |sum, row| {
                Ok::<i64, anyhow::Error>(sum + number(row, "amount")?)
            })?;
        let tax = refund_tax(number(row, "total")?, number(row, "tax")?, prior, amount)?;
        let mut lines = vec![line(
            "billing:processor-clearing",
            "asset",
            "credit",
            amount,
        )];
        if amount > tax {
            lines.push(line("billing:sales", "income", "debit", amount - tax));
        }
        if tax > 0 {
            lines.push(line("billing:tax-payable", "liability", "debit", tax));
        }
        let day = crate::clock::unix_seconds().div_euclid(86_400);
        let stages = posting_stages(
            &json!({"source":source,"day":day,"currency":currency,"lines":lines}),
            &self.merchant,
            "business:billing",
            0,
        )?;
        Ok((
            format!("not {{$journal_existing isa journal_posting,has journal_key {key};}};"),
            stages,
        ))
    }

    pub(crate) async fn invoice_journal(
        &self,
        id: &str,
        status: &str,
        now: i64,
    ) -> Result<(String, String)> {
        // Sandbox rollout covers invoices with an explicit saved tax breakdown.
        if !self.runtime.sandbox || !matches!(status, "open" | "processing" | "paid" | "void") {
            return Ok(Default::default());
        }

        let issued_source = format!("billing:invoice:{id}");
        let paid_source = format!("billing:payment:{id}");
        let void_source = format!("billing:void:{id}");
        let key = |source: &str| {
            quoted(&format!(
                "{}:{}{source}",
                self.merchant.len(),
                self.merchant
            ))
        };
        let rows = self.read(format!(
            r#"{} $p has bill_tax $tax;
             fetch {{"amount":$i.bill_amount,"currency":bill_invoice_currency($i),"issued":$i.bill_anchor,"tax":$tax,
             "issued_entry":[match (company:$t,posting:$j) isa journal_owner;$j has journal_key {};fetch {{"source":$j.journal_source}};],
             "paid_entry":[match (company:$t,posting:$j) isa journal_owner;$j has journal_key {};fetch {{"source":$j.journal_source}};],
             "void_entry":[match (company:$t,posting:$j) isa journal_owner;$j has journal_key {};fetch {{"source":$j.journal_source}};]}};"#,
            self.invoice_match(id)?,key(&issued_source),key(&paid_source),key(&void_source)
        )).await?;
        let row = match rows.as_slice() {
            [] => return Ok(Default::default()),
            [row] => row,
            _ => anyhow::bail!("Ambiguous invoice accounting source"),
        };
        let amount = number(row, "amount")?;
        let tax = number(row, "tax")?;
        ensure!((0..=amount).contains(&tax), "Invalid invoice tax amount");
        let issued = number(row, "issued")?;
        let currency = string(row, "currency")?;
        let exists = |field: &str| row[field].get(0).is_some();
        let mut entries = Vec::new();
        if status == "void" {
            if exists("issued_entry") && !exists("void_entry") {
                entries.push((void_source, now, invoice_lines(amount, tax, true)));
            }
        } else {
            if !exists("issued_entry") {
                entries.push((issued_source, issued, invoice_lines(amount, tax, false)));
            }
            if status == "paid" && !exists("paid_entry") {
                // Provider confirmation creates a clearing balance. The payout
                // and bank reconciliation will move it to cash separately.
                entries.push((
                    paid_source,
                    now,
                    vec![
                        line("billing:processor-clearing", "asset", "debit", amount),
                        line("billing:receivables", "asset", "credit", amount),
                    ],
                ));
            }
        }
        let mut guards = String::new();
        let mut stages = String::new();
        for (slot, (source, seconds, lines)) in entries.into_iter().enumerate() {
            guards.push_str(&format!(
                "not {{$journal_existing{slot} isa journal_posting,has journal_key {};}};",
                key(&source)
            ));
            let day = i32::try_from(seconds.div_euclid(86_400))?;
            stages.push_str(&posting_stages(
                &json!({"source":source,"day":day,"currency":currency,"lines":lines}),
                &self.merchant,
                "business:billing",
                slot,
            )?);
        }
        Ok((guards, stages))
    }
}

fn line(account: &str, class: &str, side: &str, amount: i64) -> Value {
    json!({"account":account,"class":class,"side":side,"amount_minor":amount})
}

fn invoice_lines(amount: i64, tax: i64, reverse: bool) -> Vec<Value> {
    let (debit, credit) = if reverse {
        ("credit", "debit")
    } else {
        ("debit", "credit")
    };
    let mut lines = vec![line("billing:receivables", "asset", debit, amount)];
    if amount > tax {
        lines.push(line("billing:sales", "income", credit, amount - tax));
    }
    if tax > 0 {
        lines.push(line("billing:tax-payable", "liability", credit, tax));
    }
    lines
}

// Allocate the original tax by cumulative refunded amount so rounding remains
// consistent across partial refunds and all tax is reversed on a full refund.
fn refund_tax(total: i64, tax: i64, prior: i64, amount: i64) -> Result<i64> {
    ensure!(
        total > 0
            && (0..=total).contains(&tax)
            && prior >= 0
            && amount > 0
            && prior.checked_add(amount).is_some_and(|sum| sum <= total),
        "Invalid refund allocation"
    );
    let allocation = |subtotal: i64| {
        (i128::from(subtotal) * i128::from(tax) + i128::from(total / 2)) / i128::from(total)
    };
    Ok(i64::try_from(
        allocation(prior + amount) - allocation(prior),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_refund_reverses_original_tax_and_partials_do_not_lose_rounding() {
        assert_eq!(refund_tax(100, 0, 0, 100).unwrap(), 0);
        assert_eq!(refund_tax(100, 7, 0, 100).unwrap(), 7);
        assert_eq!(refund_tax(100, 7, 0, 50).unwrap(), 4);
        assert_eq!(refund_tax(100, 7, 50, 50).unwrap(), 3);
        assert!(refund_tax(100, 7, 50, 51).is_err());
    }
}
