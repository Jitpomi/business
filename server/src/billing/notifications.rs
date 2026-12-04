//! Durable notification claims. An uncertain send requires reconciliation, not blind resend.
use super::{
    billing_schema::quoted,
    engine::{number, string, Engine},
};
use anyhow::{ensure, Result};
#[derive(Clone, Copy, PartialEq, Eq)]
enum NoticeSource {
    Manual,
    PaymentWebhook,
    BillingCycle,
}

impl Engine {
    pub async fn notify_invoice(&self, id: &str) -> Result<usize> {
        self.send_invoice_notice(id, NoticeSource::Manual).await
    }

    /// Called after a verified provider observation is persisted by the webhook.
    pub(super) async fn notify_confirmed_receipt(&self, id: &str) -> Result<usize> {
        self.send_invoice_notice(id, NoticeSource::PaymentWebhook)
            .await
    }

    async fn send_invoice_notice(&self, id: &str, source: NoticeSource) -> Result<usize> {
        let receipt_only = source == NoticeSource::PaymentWebhook;
        if self.runtime.notification.is_none() {
            return Ok(0);
        }
        let archived = self.read(format!(r#"{} (invoice:$i,notice:$archive) isa bill_notice_owner;$archive has bill_status "imported-history";fetch {{"id":$i.bill_key}};"#,self.invoice_match(id)?)).await?;
        if !archived.is_empty() {
            return Ok(0);
        }
        // Fresh provider state avoids reminders based only on an old local observation.
        if !receipt_only {
            self.reconcile(id).await?;
        }
        let now = crate::clock::unix_seconds();
        let interval = self.runtime.reminder_days;
        let rows=self.read(format!(r#"{} let $kind,$bucket=cfg_notice_decision($i,{now},{interval});fetch {{"email":$c.bill_email,"customer":$c.name,"merchant":$t.name,"description":$i.name,"amount":$i.bill_amount,"currency":bill_invoice_currency($i),"due":$i.bill_next,"status":$i.bill_status,"url":$i.bill_url,"kind":$kind,"bucket":$bucket,"breakdown":[match $p has bill_subtotal $subtotal,has bill_discount $discount,has bill_service_fee $fee,has bill_tax $tax;fetch {{"subtotal":$subtotal,"discount":$discount,"service_fee":$fee,"tax":$tax}};],"checkout_breakdown":[match (plan:$p,order:$order) isa commerce_execution;let $subtotal,$discount,$tax,$total=cx_totals($order);$i has bill_amount == $total;let $shipping=$total - $subtotal + $discount - $tax;fetch {{"subtotal":$subtotal,"discount":$discount,"shipping":$shipping,"tax":$tax}};]}};"#,self.invoice_match(id)?)).await?;
        let Some(row) = rows.first() else {
            return Ok(0);
        };
        ensure!(rows.len() == 1, "Ambiguous invoice notice");
        let due = number(row, "due")?;
        let category = string(row, "kind")?;
        if receipt_only && category != "receipt" {
            return Ok(0);
        }
        let bucket = number(row, "bucket")?;
        let kind = if category == "reminder" {
            format!("reminder-{bucket}")
        } else {
            category.into()
        };
        let key = format!("{id}-{kind}");
        let exists=self.read(format!(r#"{} (invoice:$i,notice:$n) isa bill_notice_owner;$n has bill_key {};fetch {{"status":$n.bill_status}};"#,self.invoice_match(id)?,quoted(&key))).await?;
        if !exists.is_empty() {
            return Ok(0);
        }
        let recipient = string(row, "email")?;
        if let Err(error) = self.runtime.validate_delivery(recipient) {
            if source != NoticeSource::Manual && self.runtime.sandbox {
                return Ok(0);
            }
            return Err(error);
        }
        let amount =
            crate::finance::display_money(string(row, "currency")?, number(row, "amount")?)?;
        let description = string(row, "description")?;
        let url = string(row, "url")?;
        let due = time::OffsetDateTime::from_unix_timestamp(due)?;
        let due_text = due.format(time::macros::format_description!(
            "[year]-[month]-[day] [hour]:[minute] UTC"
        ))?;
        let values = std::collections::BTreeMap::from([
            ("invoice_id", id.to_owned()),
            ("description", description.to_owned()),
            ("amount", amount.clone()),
            ("due_at", due_text),
            ("url", url.to_owned()),
            ("refund_id", String::new()),
        ]);
        let custom = self.checkout_message(id, category, values).await?;
        let due_date = due.format(time::macros::format_description!(
            "[month repr:short] [day padding:none], [year]"
        ))?;
        let mut breakdown = Vec::new();
        if let Some(parts) = row["breakdown"]
            .get(0)
            .or_else(|| row["checkout_breakdown"].get(0))
        {
            for (key, label) in [
                ("subtotal", "Subtotal"),
                ("discount", "Discount"),
                ("service_fee", "Service fee"),
                ("shipping", "Shipping"),
                ("tax", "Tax"),
            ] {
                if let Some(value) = parts[key].as_i64().filter(|value| *value > 0) {
                    let formatted = crate::finance::display_money(string(row, "currency")?, value)?;
                    breakdown.push((
                        label,
                        if key == "discount" {
                            format!("−{formatted}")
                        } else {
                            formatted
                        },
                    ));
                }
            }
            if let Some(tax) = parts["tax"].as_i64().filter(|value| *value > 0) {
                let before_tax = number(row, "amount")? - tax;
                let formatted =
                    crate::finance::display_money(string(row, "currency")?, before_tax)?;
                breakdown.insert(breakdown.len() - 1, ("Total before tax", formatted));
            }
        }
        let (subject, text, html) = super::email::BillingEmail {
            kind: category,
            merchant: row["merchant"].as_str().unwrap_or("JITPOMI"),
            customer: row["customer"].as_str().unwrap_or(""),
            description,
            amount: &amount,
            due: (category != "receipt").then_some(due_date.as_str()),
            breakdown: &breakdown,
            invoice_ref: id,
            refund_ref: None,
            hosted_url: url,
            sandbox: self.runtime.sandbox,
        }
        .render(custom);
        self.write(format!(r#"{} let $kind,$bucket=cfg_notice_decision($i,{now},{interval});$kind=={};$bucket=={bucket};not {{$n isa bill_notice,has bill_key {};}};select $t,$i;distinct;
   insert $n isa bill_notice,has bill_key {},has bill_status "sending",has bill_updated {now};(invoice:$i,notice:$n) isa bill_notice_owner;fetch {{"id":$n.bill_key}};"#,self.invoice_match(id)?,quoted(category),quoted(&key),quoted(&key))).await?;
        let result = self
            .runtime
            .send(crate::finance::Message {
                to: recipient.into(),
                subject,
                text,
                html: Some(html),
                key: key.clone(),
            })
            .await;
        let status = match &result {
            Ok(id) => format!("accepted:{id}"),
            Err(_) => "attention".into(),
        };
        self.write(format!(r#"{} (invoice:$i,notice:$n) isa bill_notice_owner;$n has bill_key {},has bill_status "sending";select $t,$n;distinct;update $n has bill_status {};fetch {{"id":$n.bill_key}};"#,self.invoice_match(id)?,quoted(&key),quoted(&status))).await?;
        result?;
        Ok(1)
    }
    pub async fn send_notices(&self) -> Result<(usize, usize)> {
        if self.runtime.notification.is_none() {
            return Ok((0, 0));
        }
        let rows = self.notification_candidates().await?;
        let mut sent = 0;
        let mut errors = 0;
        for row in rows {
            let id = string(&row, "id")?;
            self.mark_attempt(id).await?;
            match self
                .send_invoice_notice(id, NoticeSource::BillingCycle)
                .await
            {
                Ok(count) => sent += count,
                Err(_) => errors += 1,
            }
        }
        Ok((sent, errors))
    }
    pub async fn notification_candidates(&self) -> Result<Vec<serde_json::Value>> {
        let rows=self.read(format!(r#"{} (merchant:$t,customer:$c) isa bill_account;(customer:$c,plan:$p) isa bill_plan_owner;(plan:$p,invoice:$i) isa bill_invoice_owner;not {{(invoice:$i,notice:$archive) isa bill_notice_owner;$archive has bill_status "imported-history";}};
  {{$i has bill_status "open";}} or {{$i has bill_status "paid";not {{(invoice:$i,notice:$n) isa bill_notice_owner;$n has bill_key $key;$i has bill_key $id;let $receipt=$id+"-receipt";$key==$receipt;}};}};
  $i has bill_updated $updated;select $i,$updated;distinct;sort $updated;limit 20;fetch {{"id":$i.bill_key}};"#,self.prefix())).await?;
        Ok(rows)
    }
}
