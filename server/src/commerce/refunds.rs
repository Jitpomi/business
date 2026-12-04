//! One durable provider submission per request, followed only by read-only recovery.
use crate::billing::{
    billing_schema::quoted as q,
    engine::{number, string, Engine},
};
use crate::finance::{Message, RefundObservation, RefundState, RefundWebhook};
use anyhow::{ensure, Result};
impl Engine {
    fn refund_match(&self, id: &str) -> String {
        format!(
            "{} (merchant:$t,customer:$c) isa bill_account;(customer:$c,plan:$p) isa bill_plan_owner;(plan:$p,invoice:$i) isa bill_invoice_owner;(invoice:$i,request:$r) isa commerce_refund_owner;$r has cx_id {};",
            self.prefix(),
            q(id)
        )
    }
    pub async fn process_refunds(&self) -> Result<usize> {
        self.process_selected_refunds(None).await
    }

    /// A staff request can run its own durable claim independently of recurring billing.
    pub(crate) async fn submit_refund(
        &self,
        invoice: &str,
        request: &str,
    ) -> Result<serde_json::Value> {
        ensure!(
            self.runtime.sandbox,
            dog_core::DogError::forbidden("Refunds are available only in test mode").into_anyhow()
        );
        let query = format!(
            "{} $i has bill_key {};fetch {{'id':$r.cx_id,'status':$r.cx_refund_status}};",
            self.refund_match(request),
            q(invoice)
        );
        ensure!(
            self.read(query.clone()).await?.len() == 1,
            dog_core::DogError::not_found("Refund request unavailable").into_anyhow()
        );
        self.process_selected_refunds(Some(request)).await?;
        let rows = self.read(query).await?;
        rows.into_iter().next().ok_or_else(|| {
            dog_core::DogError::not_found("Refund request unavailable").into_anyhow()
        })
    }

    async fn process_selected_refunds(&self, request: Option<&str>) -> Result<usize> {
        if !self.runtime.sandbox {
            return Ok(0);
        }
        let scope = request
            .map(|id| format!("$r has cx_id {};", q(id)))
            .unwrap_or_default();
        let rows=self.read(format!("{} (merchant:$t,customer:$c) isa bill_account;(customer:$c,plan:$p) isa bill_plan_owner;(plan:$p,invoice:$i) isa bill_invoice_owner;(invoice:$i,request:$r) isa commerce_refund_owner;{scope}$r has cx_refund_status $status,has cx_created $created;$status!='succeeded';$status!='failed';select $r,$i,$c,$created;sort $created;limit 10;fetch {{'id':$r.cx_id,'status':$r.cx_refund_status,'cancel':cx_refund_cancelled($r),'amount':$r.cx_amount,'plugin':$i.bill_provider,'invoice':$i.bill_external_id,'customer':$c.bill_key}};",self.prefix())).await?;
        let mut count = 0;
        for row in rows {
            let id = string(&row, "id")?;
            if row["cancel"] == true {
                self.write(format!("{} let $cancel=cx_refund_cancelled($r);$cancel==true;select $t,$r;update $r has cx_refund_status 'failed';match $r has cx_busy $busy;delete has $busy of $r;fetch {{'id':$r.cx_id}};",self.refund_match(id))).await?;
                continue;
            }
            let plugin_id = string(&row, "plugin")?;
            let plugin = self.runtime.financial(plugin_id)?;
            if !plugin.capabilities().refunds {
                continue;
            }
            plugin.ready()?;
            let invoice = string(&row, "invoice")?;
            let observation = if row["status"] == "queued" {
                let at = crate::clock::native_utc();
                let claim=self.write(format!("{} let $allowed=cx_refund_claim($t,$r,{at});$allowed==true;select $t,$r;distinct;update $r has cx_refund_status 'processing';fetch {{'id':$r.cx_id}};",self.refund_match(id))).await;
                if let Err(e) = claim {
                    // A raced/uncertain claim never authorizes a provider submission.
                    if e.downcast_ref::<dog_core::DogError>()
                        .is_some_and(|e| e.kind == dog_core::ErrorKind::Conflict)
                    {
                        continue;
                    }
                    return Err(e);
                }
                match plugin.refund(invoice, id, number(&row, "amount")?).await {
                    Ok(value) => Some(value),
                    Err(error)
                        if error
                            .downcast_ref::<crate::finance::RefundNotSubmitted>()
                            .is_some() =>
                    {
                        self.write(format!("{} let $valid=cx_refund_not_submitted($r);$valid==true;select $t,$r;update $r has cx_refund_status 'failed';match $r has cx_busy $busy;delete has $busy of $r;fetch {{'id':$r.cx_id}};",self.refund_match(id))).await?;
                        None
                    }
                    Err(_) => {
                        self.write(format!("{} $r has cx_refund_status 'processing';select $t,$r;update $r has cx_refund_status 'attention';fetch {{'id':$r.cx_id}};",self.refund_match(id))).await?;
                        None
                    }
                }
            } else {
                plugin.find_refund(invoice, id).await?
            };
            if let Some(value) = observation {
                // Customer/external reference attestation is the plugin boundary; money,
                // request binding and state transition are checked natively in this write.
                let customer = self.customer(string(&row, "customer")?).await?;
                ensure!(
                    Self::binding(&customer, plugin_id)? == value.customer,
                    "Refund customer binding mismatch"
                );
                self.apply_refund(id, plugin_id, &value).await?;
                count += 1;
            }
        }
        self.send_refund_notices(request).await?;
        Ok(count)
    }
    /// Only an existing Business request that has already been claimed can settle
    /// from a Stripe event. Observe the refund through its issuing connection.
    pub(crate) async fn confirm_stripe_refund(
        &self,
        plugin_id: &str,
        event: &RefundWebhook,
    ) -> Result<()> {
        if !self.runtime.sandbox {
            return Ok(());
        }
        let rows = self.read(format!(
            "{} $i has bill_key {},has bill_provider {};fetch {{'status':$r.cx_refund_status,'external':[$r.cx_external],'invoice':$i.bill_external_id,'customer':$c.bill_key}};",
            self.refund_match(&event.request_id), q(&event.invoice_id), q(plugin_id)
        )).await?;
        let Some(row) = rows.first() else {
            return Ok(());
        };
        ensure!(rows.len() == 1, "Ambiguous refund binding");
        match string(row, "status")? {
            "queued" | "failed" => return Ok(()),
            "succeeded" => {
                ensure!(
                    row["external"][0] == event.external_id,
                    "Refund webhook reference mismatch"
                );
            }
            _ => {
                let plugin = self.runtime.financial(plugin_id)?;
                ensure!(
                    plugin.brand() == Some("stripe"),
                    "Refund connection is not Stripe"
                );
                let Some(observed) = plugin
                    .find_refund(string(row, "invoice")?, &event.request_id)
                    .await?
                else {
                    anyhow::bail!("Stripe refund observation is not available yet");
                };
                ensure!(
                    observed.external_id == event.external_id,
                    "Refund webhook reference mismatch"
                );
                let customer = self.customer(string(row, "customer")?).await?;
                ensure!(
                    Self::binding(&customer, plugin_id)? == observed.customer,
                    "Refund customer binding mismatch"
                );
                self.apply_refund(&event.request_id, plugin_id, &observed)
                    .await?;
            }
        }
        self.send_refund_notices(Some(&event.request_id)).await
    }

    async fn apply_refund(&self, id: &str, plugin: &str, v: &RefundObservation) -> Result<()> {
        crate::finance::opaque_id(&v.external_id)?;
        let next = v.state.as_str();
        let release = if v.state == RefundState::Pending {
            String::new()
        } else {
            "match $r has cx_busy $busy;delete has $busy of $r;".into()
        };
        let scope = self.refund_match(id);
        let (journal_guard, journal_stages) = if v.state == RefundState::Succeeded {
            self.refund_journal(&scope, id, v.amount_minor, &v.currency)
                .await?
        } else {
            Default::default()
        };
        let result = self.write(format!("{} let $valid=cx_refund_observation($r,{},{},{},{},{},{},{});$valid==true;{journal_guard}select $t,$r;distinct;update $r has cx_refund_status {},has cx_external {},has cx_external_binding {};{release}{journal_stages}fetch {{'id':$r.cx_id}};",scope,q(&v.request_id),q(&v.invoice_id),q(plugin),v.amount_minor,q(&v.currency),q(&v.external_id),q(next),q(next),q(&v.external_id),q(&format!("{}:{plugin}:{}",self.merchant,v.external_id)))).await;
        if let Err(error) = result {
            // An identical observation may already be committed by another worker.
            // This read never authorizes a second provider submission.
            let recorded = self.read(format!("{} $r has cx_refund_status {},has cx_external {},has cx_external_binding {};fetch {{'id':$r.cx_id}};",self.refund_match(id),q(next),q(&v.external_id),q(&format!("{}:{plugin}:{}",self.merchant,v.external_id)))).await?;
            if recorded.len() != 1 {
                return Err(error);
            }
        } else {
            self.signal_invoice_change(self.refund_match(id));
        }
        Ok(())
    }
    async fn send_refund_notices(&self, request: Option<&str>) -> Result<()> {
        if self.runtime.notification.is_none() {
            return Ok(());
        }
        let scope = request
            .map(|id| format!("$r has cx_id {};", q(id)))
            .unwrap_or_default();
        let rows=self.read(format!("{} (merchant:$t,customer:$c) isa bill_account;(customer:$c,plan:$p) isa bill_plan_owner;(plan:$p,invoice:$i) isa bill_invoice_owner;(invoice:$i,request:$r) isa commerce_refund_owner;{scope}$r has cx_refund_status 'succeeded',has cx_id $id;let $enabled=cfg_notice_enabled($i,'refund');$enabled==true;let $key=$id+'-refund-receipt';not {{$n isa bill_notice,has bill_key == $key;}};select $r,$i,$c,$t,$key;limit 10;fetch {{'id':$r.cx_id,'invoice':$i.bill_key,'amount':$r.cx_amount,'currency':bill_invoice_currency($i),'email':$c.bill_email,'merchant':$t.name,'customer':$c.name,'description':$i.name,'url':$i.bill_url}};",self.prefix())).await?;
        for row in rows {
            let key = format!("{}-refund-receipt", string(&row, "id")?);
            let recipient = string(&row, "email")?;
            let at = crate::clock::unix_seconds();
            let invoice = string(&row, "invoice")?;
            if let Err(error) = self.runtime.validate_delivery(recipient) {
                if !self.runtime.sandbox {
                    return Err(error);
                }
                if request.is_none() {
                    self.claim_refund_notice(invoice, &key, "suppressed", at)
                        .await?;
                }
                continue;
            }
            let amount =
                crate::finance::display_money(string(&row, "currency")?, number(&row, "amount")?)?;
            let values = std::collections::BTreeMap::from([
                ("invoice_id", invoice.to_owned()),
                ("description", string(&row, "description")?.into()),
                ("amount", amount.clone()),
                ("due_at", String::new()),
                ("url", row["url"].as_str().unwrap_or_default().into()),
                ("refund_id", string(&row, "id")?.to_owned()),
            ]);
            let custom = self.checkout_message(invoice, "refund", values).await?;
            let (subject, text, html) = crate::billing::email::BillingEmail {
                kind: "refund",
                merchant: row["merchant"].as_str().unwrap_or("JITPOMI"),
                customer: row["customer"].as_str().unwrap_or(""),
                description: string(&row, "description")?,
                amount: &amount,
                due: None,
                invoice_ref: invoice,
                breakdown: &[],
                refund_ref: Some(string(&row, "id")?),
                hosted_url: row["url"].as_str().unwrap_or_default(),
                sandbox: self.runtime.sandbox,
            }
            .render(custom);
            if !self
                .claim_refund_notice(invoice, &key, "sending", at)
                .await?
            {
                continue;
            }
            let result = self
                .runtime
                .send(Message {
                    to: recipient.into(),
                    key: key.clone(),
                    subject,
                    text,
                    html: Some(html),
                })
                .await;
            let status = result
                .map(|id| format!("accepted:{id}"))
                .unwrap_or_else(|_| "attention".into());
            self.write(format!("{} (invoice:$i,notice:$n) isa bill_notice_owner;$n has bill_key {},has bill_status 'sending';select $t,$n;update $n has bill_status {};fetch {{'id':$n.bill_key}};",self.invoice_match(invoice)?,q(&key),q(&status))).await?;
        }
        Ok(())
    }

    async fn claim_refund_notice(
        &self,
        invoice: &str,
        key: &str,
        status: &str,
        at: i64,
    ) -> Result<bool> {
        let claim = self.write(format!("{} let $enabled=cfg_notice_enabled($i,'refund');$enabled==true;not {{$n isa bill_notice,has bill_key {};}};select $t,$i;distinct;insert $n isa bill_notice,has bill_key {},has bill_status {},has bill_updated {at};(invoice:$i,notice:$n) isa bill_notice_owner;fetch {{'id':$n.bill_key}};",self.invoice_match(invoice)?,q(key),q(key),q(status))).await;
        if let Err(error) = claim {
            // The Stripe webhook and the submitting request may both see the
            // receipt as due. Only the transaction that owns the claim sends.
            let existing = self.read(format!(
                "{} (invoice:$i,notice:$n) isa bill_notice_owner;$n has bill_key {};fetch {{'id':$n.bill_key}};",
                self.invoice_match(invoice)?, q(key)
            )).await?;
            if existing.len() == 1 {
                return Ok(false);
            }
            return Err(error);
        }
        Ok(true)
    }
}
