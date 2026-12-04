//! Explicit additive accounting migration for versioned development databases.
use anyhow::{ensure, Result};
use typedb_driver::TransactionType;

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    ensure!(
        args.len() == 3 && matches!(args[1].as_str(), "--check" | "--apply"),
        "Usage: migrate_accounting_sandbox [--check|--apply] VERSIONED_DEV_DATABASE"
    );
    let database = &args[2];
    ensure!(
        server::database::development_version(database).is_some(),
        "The accounting migration requires a versioned development database"
    );
    dotenvy::from_path(std::env::var("BUSINESS_ENV_FILE")?)?;
    let driver = dog_typedb::TypeDBDriverFactory::connect(
        &std::env::var("TYPEDB_ADDR")?,
        &std::env::var("TYPEDB_USERNAME")?,
        &std::env::var("TYPEDB_PASSWORD")?,
        true,
    )
    .await?;
    server::database::verify(&driver, database).await?;
    let target = driver.databases().get(database).await?;
    let schema = target.schema().await?;
    let tx = driver
        .transaction(database, TransactionType::Schema)
        .await?;
    if !schema.contains("fun bill_plan_amounts_valid") {
        for query in include_str!("../../migrations/invoice-amount-breakdown.tql").split("\nend;\n")
        {
            tx.query(query.trim()).await?;
        }
    }
    if !schema.contains("entity journal_posting") {
        tx.query(include_str!("../../migrations/accounting-journal.tql"))
            .await?;
    }
    if args[1] == "--apply" {
        tx.commit().await?;
        server::database::verify_runtime(&driver, database).await?;
        println!("Accounting schema verified in {database}");
    } else {
        tx.close().await?;
        println!("Accounting migration validated and discarded in {database}");
    }
    Ok(())
}
