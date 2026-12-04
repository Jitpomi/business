//! Validate the external-operation envelope before resolving tenant plugins.
use anyhow::{ensure, Result};
use serde_json::Value;
pub fn action(data: &Value) -> Result<&str> {
    let action = crate::billing::access::field(data, "action")?;
    ensure!(
        matches!(
            action,
            "checkout_configuration"
                | "payment_form"
                | "reconcile_invoice"
                | "submit_refund"
                | "checkout_options"
                | "history"
                | "payment_methods"
                | "setup_method"
                | "confirm_method"
                | "detach_method"
                | "journal_post"
                | "journal_trial_balance"
                | "journal_profit_and_loss"
                | "journal_balance_sheet"
                | "payment_reconciliation"
        ),
        dog_core::DogError::bad_request("Unsupported financial plugin operation").into_anyhow()
    );
    Ok(action)
}
