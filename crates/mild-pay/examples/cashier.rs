//! Cashier payments: a down payment, the final payment, and a partial refund.
//!
//! ```text
//! cargo run -p mild-pay --example cashier
//! ```

use mild_pay::ledger::{self, ManualMethod, NewPayable, PayableRef, PayableTotals};
use mild_pay::migration::{Migrator, MigratorTrait};

fn show(step: &str, t: &PayableTotals) {
    println!(
        "{step:<28} due {:>9}  paid {:>9}  refunded {:>7}  balance {:>7}",
        t.due, t.paid, t.refunded, t.balance
    );
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // an in-memory SQLite database; any postgres:// or sqlite: URL works the same
    let db = mild_pay::db::connect("sqlite::memory:").await?;
    Migrator::up(&db, None).await?;

    // what is owed for order 1001
    let order = PayableRef::new("order", 1001);
    ledger::create_payable(
        &db,
        NewPayable {
            payable: order.clone(),
            amount_due: 1_000_000,
            organization_id: 1,
            unit_id: None,
        },
    )
    .await?;
    show("order created", &ledger::totals(&db, &order).await?);

    // a down payment in cash, checked by staff member 11
    let dp = ledger::record_manual(&db, &order, ManualMethod::Cash, 300_000, 11).await?;
    show("down payment (cash)", &ledger::totals(&db, &order).await?);

    // more than what is still due is refused
    let too_much = ledger::record_manual(&db, &order, ManualMethod::Cash, 700_001, 11).await;
    println!("paying 700001 is refused:    {}", too_much.unwrap_err());

    // the final payment by bank transfer, checked by staff member 12
    ledger::record_manual(&db, &order, ManualMethod::Transfer, 700_000, 12).await?;
    let settled = ledger::totals(&db, &order).await?;
    show("final payment (transfer)", &settled);
    assert!(settled.is_settled());

    // 100000 of the down payment goes back in cash (staff member 12)
    ledger::record_manual_refund(&db, dp.id, ManualMethod::Cash, 100_000, 12, "discount").await?;
    let after = ledger::totals(&db, &order).await?;
    show("partial refund (cash)", &after);
    assert_eq!(
        (after.paid, after.refunded, after.balance),
        (1_000_000, 100_000, 100_000)
    );
    Ok(())
}
