//! Canonical TypeQL sources and explicit operator provisioning. No startup migrations.
use anyhow::{ensure, Result};
use futures::TryStreamExt;
use serde_json::Value;
use typedb_driver::{Transaction, TransactionType, TypeDBDriver};
pub const SCHEMA: &str = include_str!("schema.tql");
pub const FUNCTIONS: &str = include_str!("functions.tql");
pub const SCHEMA_POLICY: &str = include_str!("schema-policy.tql");
pub const ACCOUNT_LINKS: &str = include_str!("account_links.tql");
pub const BILLING: &str = include_str!("billing.tql");
pub const COMMERCE: &str = include_str!("commerce.tql");
pub const BUSINESS_RULES: &str = include_str!("business-rules.tql");
pub async fn documents(tx: &Transaction, query: &str) -> Result<Vec<Value>> {
    let mut stream = tx.query(query).await?.into_documents();
    let mut rows = Vec::new();
    while let Some(row) = stream.try_next().await? {
        ensure!(rows.len() < 100_000, "Result limit exceeded");
        rows.push(serde_json::from_str(&row.into_json().to_string())?);
    }
    Ok(rows)
}
/// Reserved development shadow namespace; production is never inferred from it.
pub fn development_version(name: &str) -> Option<u32> {
    if name == "business_native_dev" {
        return Some(1);
    }
    let suffix = name.strip_prefix("business_native_dev_v")?;
    let version = suffix.parse::<u32>().ok()?;
    ((2..=9999).contains(&version) && suffix == version.to_string()).then_some(version)
}
pub fn target(name: &str) -> Result<()> {
    ensure!(
        matches!(name, "business_dev" | "business_prod")
            || development_version(name).is_some()
            || name
                .strip_prefix("business_backend_test_")
                .is_some_and(|s| uuid::Uuid::parse_str(s).is_ok()),
        "Use an explicit Business database"
    );
    Ok(())
}
pub async fn verify(driver: &TypeDBDriver, name: &str) -> Result<()> {
    let schema = driver.databases().get(name).await?.schema().await?;
    let compact: String = schema.chars().filter(|c| !c.is_whitespace()).collect();
    let person = schema
        .split("entity person")
        .nth(1)
        .and_then(|s| s.split(';').next())
        .unwrap_or("");
    ensure!(
        schema.contains("dog.security.scope") && schema.contains("scope_resource")
        && schema.contains("relation external_identity") && schema.contains("scope_external_identity")
        && !schema.contains("attribute password_hash") && !schema.contains("attribute credential_version") && !schema.contains("entity auth_revocation") && !schema.contains("entity account_link") && !person.contains("owns password_hash")
        && !person.contains("owns credential_version") && schema.contains("bootstrap_record")
        && compact.contains("ownsbill_bindings@card(1..1)") && compact.contains("ownsbill_method_plugin@card(1..1)"),
        "Database is not the canonical Business model; follow the explicit schema migration guides. Startup will not migrate or reset it"
    );
    Ok(())
}
pub async fn install(driver: &TypeDBDriver, name: &str) -> Result<()> {
    target(name)?;
    ensure!(
        !driver.databases().contains(name).await?,
        "Database exists; no overwrite or reset performed"
    );
    driver.databases().create(name).await?;
    // On failure leave this exact new target for inspection, never delete a database implicitly.
    let tx = driver.transaction(name, TransactionType::Schema).await?;
    tx.query(import_schema()).await?;
    tx.commit().await?;
    verify(driver, name).await
}
pub struct Owner {
    pub email: String,
    pub name: String,
    pub tenant_name: String,
    pub password: String,
}
impl Owner {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.email.len() <= 254
                && self
                    .email
                    .split_once('@')
                    .is_some_and(|(a, b)| !a.is_empty() && b.contains('.') && !b.contains('@'))
                && !self
                    .email
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace()),
            "Valid owner email required"
        );
        ensure!(
            [&self.name, &self.tenant_name]
                .iter()
                .all(|s| !s.trim().is_empty()
                    && s.len() <= 120
                    && !s.chars().any(char::is_control)),
            "Owner and tenant names must contain 1–120 characters"
        );
        ensure!(
            (12..=72).contains(&self.password.len()) && !self.password.trim().is_empty(),
            "Owner password must contain 12–72 bytes"
        );
        Ok(())
    }
}
pub async fn bootstrap(
    driver: &TypeDBDriver,
    name: &str,
    owner: Owner,
) -> Result<(String, String)> {
    target(name)?;
    owner.validate()?;
    verify(driver, name).await?;
    let hash =
        tokio::task::spawn_blocking(move || bcrypt::hash(owner.password, bcrypt::DEFAULT_COST))
            .await??;
    let identity = uuid::Uuid::new_v4().to_string();
    let local = crate::auth::Registry::configured(name)?.local()?;
    let binding = crate::auth::binding_key("urn:jitpomi:local", &identity);
    local.import(
        &identity,
        &owner.email.trim().to_ascii_lowercase(),
        &hash,
        "initial",
    )?;
    let tenant = uuid::Uuid::new_v4().to_string();
    let q = |s: &str| serde_json::to_string(s).unwrap();
    let tx = driver.transaction(name, TransactionType::Write).await?;
    let rows = documents(&tx, "match $i isa identity; fetch {'id':$i.identity_id};").await?;
    ensure!(
        rows.is_empty(),
        "Bootstrap requires an empty identity registry"
    );
    tx.query(format!(r#"insert
       $lock isa bootstrap_record,has bootstrap_id "initial";
       $t isa tenant,has tenant_id "{tenant}",has name {},has status "active",has revision "initial";
       $i isa person,has identity_id "{identity}",has email {},has name {},has status "active"; (identity:$i) isa external_identity,has auth_binding_key "{binding}",has auth_issuer "urn:jitpomi:local",has auth_subject "{identity}";
       (tenant:$t,member:$i) isa membership,has membership_role "owner",has start_at {};
    "#,q(&owner.tenant_name),q(&owner.email.trim().to_ascii_lowercase()),q(&owner.name),crate::clock::native_utc())).await?;
    tx.commit().await?;
    Ok((tenant, identity))
}
#[cfg(test)]
#[path = "../tests/unit/database/tests.rs"]
mod tests;

pub mod schema_upgrade;
pub mod snapshot;

/// Complete canonical schema for import into a new, never-overwritten database.
pub fn import_schema() -> String {
    let mut schema = String::from("define\n");
    for source in [
        SCHEMA,
        FUNCTIONS,
        BILLING,
        include_str!("ledger.tql"),
        SCHEMA_POLICY,
        ACCOUNT_LINKS,
        crate::automation::store::SCHEMA,
        crate::automation::store::POLICY_SCHEMA,
        BUSINESS_RULES,
        COMMERCE,
        include_str!("commerce-configuration-fields.tql"),
        include_str!("commerce-configuration.tql"),
    ] {
        schema.push_str(
            source
                .trim_start()
                .strip_prefix("define")
                .expect("Canonical define source"),
        );
        schema.push('\n');
    }
    schema
}

/// Runtime requires the completed native model; older offline import tools may
/// still inspect the previous canonical model without starting a new service.
pub async fn verify_runtime(driver: &TypeDBDriver, name: &str) -> Result<()> {
    verify(driver, name).await?;
    let schema = driver.databases().get(name).await?.schema().await?;
    ensure!(
        schema.contains("fun bill_plan_amounts_valid"),
        "Invoice amount breakdown migration required before startup"
    );
    ensure!(
        schema.contains("entity journal_posting")
            && schema.contains("attribute journal_recorded_at"),
        "Accounting journal migration required before startup"
    );
    ensure!(["entity bill_saved_method","fun create_invitation","fun request_identity","fun request_billing_management","fun cx_customer_pricing","fun scope_visible_tenant","fun bill_has_consent","relation bill_consent_plan","fun cx_order_terms_valid","fun cx_refund_claim","relation commerce_execution","fun bill_invoice_currency","fun bill_method_supports_plan","attribute cx_supported_currency","entity commerce_checkout","fun cx_checkout_signed_at","fun request_inline_payment_allowed","fun cx_inline_origin","fun cx_plugin_fresh","fun cx_inline_amount_valid","relation commerce_embed_origin","entity commerce_configuration","fun cfg_order_allowed","fun cfg_invoice_refunds","fun cfg_notice_enabled","fun cfg_notice_decision","fun cfg_invoice_due_days","attribute cfg_payment_theme"].iter().all(|part|schema.contains(part)),"Native account/payment model migration required; startup will not migrate or reset the database");
    let tx = driver.transaction(name, TransactionType::Read).await?;
    let versions=documents(&tx,"match $t label bootstrap_record;let $version=get_meta('jitpomi.model.version',$t);fetch {'version':$version};").await?;
    ensure!(
        versions
            .first()
            .is_some_and(|row| row["version"] == "native-accounts-v2"),
        "Complete native account/payment migration required before startup"
    );
    let rows=documents(&tx,"match $l isa account_invitation;not {$l has invitation_valid_until $until;};reduce $n=count;fetch {'count':$n};").await?;
    tx.close().await?;
    ensure!(
        rows[0]["count"] == 0,
        "Backfill original invitation expiries before starting the service"
    );
    crate::business_rules::verify(driver, name).await
}

#[cfg(test)]
mod shadow_names {
    use super::*;
    #[test]
    fn only_reserved_development_versions_are_accepted() {
        for (name, version) in [
            ("business_native_dev", 1),
            ("business_native_dev_v4", 4),
            ("business_native_dev_v5", 5),
        ] {
            assert_eq!(development_version(name), Some(version));
            assert!(target(name).is_ok());
        }
        for name in [
            "business_prod",
            "business_native_prod_v5",
            "business_native_dev_v0",
            "business_native_dev_v01",
            "business_native_dev_v5/../../business_prod",
            "business_native_dev_v10000",
        ] {
            assert_eq!(development_version(name), None);
            if name != "business_prod" {
                assert!(target(name).is_err());
            }
        }
    }
}
