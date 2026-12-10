//! A gateway that lives in memory, for tests, demos and examples: no network,
//! no keys. Not for production.
//!
//! It behaves like a real gateway as far as mild-pay can tell: checkouts get a
//! (fake) payment page, [`Gateway::status`] reports what the "customer" did,
//! checkouts can be cancelled and paid payments refunded. Your test plays the
//! customer with [`InMemoryGateway::pay`] and [`InMemoryGateway::decline`].
//!
//! ```
//! use mild_pay::gateway::{Gateway, GatewayStatus};
//! use mild_pay::status::PaymentStatus;
//! use mild_pay::testing::InMemoryGateway;
//!
//! let gateway = InMemoryGateway::new("demo");
//! assert_eq!(gateway.provider(), "demo");
//! assert!(!gateway.pay("PAY-20261122-AAAAAA"), "no checkout with that reference yet");
//! ```

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::entity::payment;
use crate::gateway::{
    CheckoutRequest, CheckoutSession, Gateway, GatewayError, GatewayStatus, RefundRequest,
    RefundResult, RefundState,
};
use crate::status::PaymentStatus;

#[derive(Debug, Clone)]
struct Checkout {
    amount: i64,
    status: PaymentStatus,
    refunded: i64,
}

#[derive(Debug)]
struct Inner {
    provider: String,
    checkouts: Mutex<HashMap<String, Checkout>>,
}

/// An in-memory [`Gateway`]; cheap to clone (clones share their state).
#[derive(Debug, Clone)]
pub struct InMemoryGateway(Arc<Inner>);

impl InMemoryGateway {
    /// A gateway answering for `provider` (the value of `pay_payments.provider`).
    pub fn new(provider: &str) -> Self {
        Self(Arc::new(Inner {
            provider: provider.to_owned(),
            checkouts: Mutex::new(HashMap::new()),
        }))
    }

    /// The customer pays the open checkout of `reference`. `false` if there is
    /// none or it is no longer payable.
    pub fn pay(&self, reference: &str) -> bool {
        self.finish(reference, PaymentStatus::Paid)
    }

    /// The customer's payment is refused (e.g. a declined card).
    pub fn decline(&self, reference: &str) -> bool {
        self.finish(reference, PaymentStatus::Failed)
    }

    /// What the gateway knows about `reference`.
    pub fn status_of(&self, reference: &str) -> Option<PaymentStatus> {
        self.0
            .checkouts
            .lock()
            .unwrap()
            .get(reference)
            .map(|c| c.status)
    }

    fn finish(&self, reference: &str, to: PaymentStatus) -> bool {
        let mut checkouts = self.0.checkouts.lock().unwrap();
        match checkouts.get_mut(reference) {
            Some(c) if c.status == PaymentStatus::Pending => {
                c.status = to;
                true
            }
            _ => false,
        }
    }
}

#[async_trait::async_trait]
impl Gateway for InMemoryGateway {
    fn provider(&self) -> &str {
        &self.0.provider
    }

    async fn create_checkout(
        &self,
        req: &CheckoutRequest,
    ) -> Result<CheckoutSession, GatewayError> {
        self.0.checkouts.lock().unwrap().insert(
            req.reference.clone(),
            Checkout {
                amount: req.amount,
                status: PaymentStatus::Pending,
                refunded: 0,
            },
        );
        Ok(CheckoutSession {
            provider_reference: format!("mem-{}", req.reference),
            // `.invalid` is reserved: this page does not exist
            redirect_url: format!("https://pay.invalid/{}/{}", self.0.provider, req.reference),
        })
    }

    async fn cancel_checkout(&self, p: &payment::Model) -> Result<(), GatewayError> {
        let mut checkouts = self.0.checkouts.lock().unwrap();
        match checkouts.get_mut(&p.reference) {
            Some(c)
                if matches!(
                    c.status,
                    PaymentStatus::Pending | PaymentStatus::Failed | PaymentStatus::Expired
                ) =>
            {
                c.status = PaymentStatus::Expired;
                Ok(())
            }
            Some(c) => Err(GatewayError::Rejected(format!(
                "payment is {}",
                c.status.as_str()
            ))),
            None => Err(GatewayError::Rejected("unknown payment".into())),
        }
    }

    async fn status(&self, p: &payment::Model) -> Result<GatewayStatus, GatewayError> {
        Ok(match self.status_of(&p.reference) {
            Some(s) => GatewayStatus::Known(s),
            None => GatewayStatus::NotFound,
        })
    }

    async fn refund(
        &self,
        p: &payment::Model,
        req: &RefundRequest,
    ) -> Result<RefundResult, GatewayError> {
        let mut checkouts = self.0.checkouts.lock().unwrap();
        let Some(c) = checkouts.get_mut(&p.reference) else {
            return Err(GatewayError::Rejected("unknown payment".into()));
        };
        if !matches!(c.status, PaymentStatus::Paid | PaymentStatus::Refunded)
            || c.refunded + req.amount > c.amount
        {
            return Err(GatewayError::Rejected("nothing left to refund".into()));
        }
        c.refunded += req.amount;
        if c.refunded == c.amount {
            c.status = PaymentStatus::Refunded;
        }
        Ok(RefundResult {
            provider_refund_id: req.refund_key.clone(),
            state: RefundState::Succeeded,
        })
    }
}
