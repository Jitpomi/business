//! Accounting rules for posting and reporting in integer minor units.
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AccountClass {
    Asset,
    Liability,
    Equity,
    Income,
    Expense,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Debit,
    Credit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub account: String,
    pub side: Side,
    pub amount_minor: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Posting {
    /// Stable source event identifier, qualified by the caller's source system.
    pub source: String,
    /// Accounting date as a day offset from 1970-01-01.
    pub day: i32,
    pub currency: String,
    pub lines: Vec<Line>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerError {
    InvalidPosting,
    Unbalanced,
    UnknownAccount,
    AccountClassConflict,
    SourceConflict,
    InvalidPeriod,
    Overflow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Balance {
    pub account: String,
    pub class: AccountClass,
    pub currency: String,
    pub debit_minor: u128,
    pub credit_minor: u128,
}

/// One company's accounting rules and report aggregation. The caller supplies
/// the company's accounts and journal in a consistent database snapshot.
#[derive(Default)]
pub struct Ledger {
    accounts: BTreeMap<String, AccountClass>,
    postings: BTreeMap<String, Posting>,
}

impl Ledger {
    pub fn register_account(
        &mut self,
        code: String,
        class: AccountClass,
    ) -> Result<(), LedgerError> {
        if code.trim().is_empty() {
            return Err(LedgerError::UnknownAccount);
        }
        if let Some(existing) = self.accounts.get(&code) {
            return if *existing == class {
                Ok(())
            } else {
                Err(LedgerError::AccountClassConflict)
            };
        }
        self.accounts.insert(code, class);
        Ok(())
    }

    /// Returns true for a new posting and false for an identical replay.
    pub fn post(&mut self, posting: Posting) -> Result<bool, LedgerError> {
        if let Some(existing) = self.postings.get(&posting.source) {
            return if existing == &posting {
                Ok(false)
            } else {
                Err(LedgerError::SourceConflict)
            };
        }
        if posting.source.trim().is_empty()
            || posting.currency.len() != 3
            || !posting
                .currency
                .bytes()
                .all(|byte| byte.is_ascii_uppercase())
            || posting.lines.len() < 2
        {
            return Err(LedgerError::InvalidPosting);
        }
        let mut totals = (0u128, 0u128);
        for line in &posting.lines {
            if !self.accounts.contains_key(&line.account) {
                return Err(LedgerError::UnknownAccount);
            }
            if line.amount_minor == 0 {
                return Err(LedgerError::InvalidPosting);
            }
            accumulate(&mut totals, line)?;
        }
        if totals.0 != totals.1 {
            return Err(LedgerError::Unbalanced);
        }
        self.postings.insert(posting.source.clone(), posting);
        Ok(true)
    }

    /// Account activity for an inclusive date range, separated by currency.
    pub fn activity(&self, start: i32, end: i32) -> Result<Vec<Balance>, LedgerError> {
        if start > end {
            return Err(LedgerError::InvalidPeriod);
        }
        let mut totals = BTreeMap::new();
        for posting in self
            .postings
            .values()
            .filter(|posting| (start..=end).contains(&posting.day))
        {
            for line in &posting.lines {
                let total = totals
                    .entry((posting.currency.as_str(), line.account.as_str()))
                    .or_insert((0u128, 0u128));
                accumulate(total, line)?;
            }
        }
        Ok(totals
            .into_iter()
            .map(
                |((currency, account), (debit_minor, credit_minor))| Balance {
                    account: account.into(),
                    class: self.accounts[account],
                    currency: currency.into(),
                    debit_minor,
                    credit_minor,
                },
            )
            .collect())
    }

    pub fn trial_balance(&self, through: i32) -> Result<Vec<Balance>, LedgerError> {
        self.activity(i32::MIN, through)
    }

    pub fn balance_sheet(&self, through: i32) -> Result<Vec<Balance>, LedgerError> {
        let mut balances = Vec::new();
        let mut earnings = BTreeMap::<String, (u128, u128)>::new();
        for row in self.trial_balance(through)? {
            if matches!(row.class, AccountClass::Income | AccountClass::Expense) {
                let total = earnings.entry(row.currency).or_default();
                total.0 = total
                    .0
                    .checked_add(row.debit_minor)
                    .ok_or(LedgerError::Overflow)?;
                total.1 = total
                    .1
                    .checked_add(row.credit_minor)
                    .ok_or(LedgerError::Overflow)?;
            } else {
                balances.push(row);
            }
        }
        balances.extend(
            earnings
                .into_iter()
                .map(|(currency, (debit, credit))| Balance {
                    account: "report:unclosed-earnings".into(),
                    currency,
                    class: AccountClass::Equity,
                    debit_minor: debit.saturating_sub(credit),
                    credit_minor: credit.saturating_sub(debit),
                }),
        );
        Ok(balances)
    }

    pub fn profit_and_loss(&self, start: i32, end: i32) -> Result<Vec<Balance>, LedgerError> {
        Ok(self
            .activity(start, end)?
            .into_iter()
            .filter(|row| matches!(row.class, AccountClass::Income | AccountClass::Expense))
            .collect())
    }
}

fn accumulate(totals: &mut (u128, u128), line: &Line) -> Result<(), LedgerError> {
    let total = match line.side {
        Side::Debit => &mut totals.0,
        Side::Credit => &mut totals.1,
    };
    *total = total
        .checked_add(line.amount_minor.into())
        .ok_or(LedgerError::Overflow)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sale_vendor_bill_and_settlement_balance_without_double_posting() {
        let mut ledger = Ledger::default();
        for (code, class) in [
            ("bank", AccountClass::Asset),
            ("receivable", AccountClass::Asset),
            ("payable", AccountClass::Liability),
            ("sales", AccountClass::Income),
            ("hosting", AccountClass::Expense),
        ] {
            ledger.register_account(code.into(), class).unwrap();
        }
        let posting = |source: &str, day, debit: &str, credit: &str, amount_minor| Posting {
            source: source.into(),
            currency: "USD".into(),
            day,
            lines: vec![
                Line {
                    account: debit.into(),
                    side: Side::Debit,
                    amount_minor,
                },
                Line {
                    account: credit.into(),
                    side: Side::Credit,
                    amount_minor,
                },
            ],
        };
        ledger
            .post(posting("invoice", 1, "receivable", "sales", 10_000))
            .unwrap();
        ledger
            .post(posting("supplier-bill", 1, "hosting", "payable", 3_000))
            .unwrap();
        let settlement = posting("payment", 2, "bank", "receivable", 10_000);
        assert_eq!(ledger.post(settlement.clone()), Ok(true));
        assert_eq!(ledger.post(settlement), Ok(false));
        assert_eq!(
            ledger.post(posting("payment", 2, "bank", "receivable", 1)),
            Err(LedgerError::SourceConflict)
        );
        ledger
            .post(posting("supplier-payment", 2, "payable", "bank", 3_000))
            .unwrap();

        let balance = ledger.trial_balance(2).unwrap();
        assert_eq!(
            balance.iter().map(|row| row.debit_minor).sum::<u128>(),
            26_000
        );
        assert_eq!(
            balance.iter().map(|row| row.credit_minor).sum::<u128>(),
            26_000
        );
        let bank = balance.iter().find(|row| row.account == "bank").unwrap();
        assert_eq!(bank.debit_minor - bank.credit_minor, 7_000);
        assert_eq!(ledger.profit_and_loss(1, 1).unwrap().len(), 2);
        assert!(ledger.profit_and_loss(2, 2).unwrap().is_empty());
        let sheet = ledger.balance_sheet(2).unwrap();
        let current_earnings = sheet
            .iter()
            .find(|row| row.account == "report:unclosed-earnings")
            .unwrap();
        assert_eq!(
            (current_earnings.debit_minor, current_earnings.credit_minor),
            (0, 7_000)
        );
        assert!(!sheet
            .iter()
            .any(|row| row.account == "sales" || row.account == "hosting"));

        let mut unbalanced = posting("bad", 2, "bank", "sales", 100);
        unbalanced.lines[1].amount_minor = 90;
        assert_eq!(ledger.post(unbalanced), Err(LedgerError::Unbalanced));
        assert_eq!(ledger.trial_balance(2).unwrap(), balance);
    }
}
