//! In-memory [`Gateway`] for tests: scripted answers per payment reference,
//! an optional gate that holds calls open, and in-flight tracking shared by
//! every clone (so several reconcilers can share one mock).

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mild_pay::entity::payment;
use mild_pay::gateway::{
    CheckoutRequest, CheckoutSession, Gateway, GatewayError, GatewayStatus, RefundRequest,
    RefundResult, RefundState,
};
use tokio::sync::Semaphore;

pub const PROVIDER: &str = "mockpay";

#[derive(Clone)]
pub enum Answer {
    Status(GatewayStatus),
    Error(GatewayError),
    /// Answer after sleeping (to trigger the reconciler's timeout).
    Slow(Duration, GatewayStatus),
}

#[derive(Default)]
struct Inner {
    provider: String,
    /// `None`: succeed with `https://pay.<provider>.test/<reference>`.
    checkout_answer: Mutex<Option<GatewayError>>,
    checkouts: Mutex<Vec<CheckoutRequest>>,
    /// Scripted refund answers, used in order; empty: succeed.
    refund_answers: Mutex<std::collections::VecDeque<Result<RefundState, GatewayError>>>,
    refunds: Mutex<Vec<RefundRequest>>,
    /// Scripted cancel answers, used in order; empty: succeed.
    cancel_answers: Mutex<std::collections::VecDeque<Result<(), GatewayError>>>,
    cancels: Mutex<Vec<String>>,
    /// References whose customer pays at the moment cancel is called.
    paid_on_cancel: Mutex<std::collections::HashSet<String>>,
    answers: Mutex<HashMap<String, Answer>>,
    calls: Mutex<Vec<String>>,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    /// When set, each call waits for one permit.
    gate: Mutex<Option<Arc<Semaphore>>>,
    /// Per-call delay, to widen race windows.
    delay: Mutex<Duration>,
}

#[derive(Clone)]
pub struct MockGateway(Arc<Inner>);

impl Default for MockGateway {
    fn default() -> Self {
        Self::for_provider(PROVIDER)
    }
}

impl MockGateway {
    pub fn new() -> Self {
        Self::default()
    }

    /// A mock that stands in for `provider` (e.g. "midtrans").
    pub fn for_provider(provider: &str) -> Self {
        Self(Arc::new(Inner {
            provider: provider.to_owned(),
            ..Default::default()
        }))
    }

    /// The provider name this mock answers for.
    pub fn provider_name(&self) -> String {
        self.0.provider.clone()
    }

    /// Makes `create_checkout` fail with `error`.
    pub fn fail_checkout(&self, error: GatewayError) -> &Self {
        *self.0.checkout_answer.lock().unwrap() = Some(error);
        self
    }

    /// The next refund call answers `answer` (queued; later calls succeed).
    pub fn next_refund(&self, answer: Result<RefundState, GatewayError>) -> &Self {
        self.0.refund_answers.lock().unwrap().push_back(answer);
        self
    }

    /// The next cancel_checkout call answers `answer` (queued; later calls succeed).
    pub fn next_cancel(&self, answer: Result<(), GatewayError>) -> &Self {
        self.0.cancel_answers.lock().unwrap().push_back(answer);
        self
    }

    /// Simulates the customer paying `reference` in the moment it is cancelled:
    /// the cancel is refused and the status becomes PAID.
    pub fn paid_during_cancel(&self, reference: &str) -> &Self {
        self.0
            .paid_on_cancel
            .lock()
            .unwrap()
            .insert(reference.to_owned());
        self
    }

    /// References whose checkout was cancelled (in call order, failures included).
    pub fn cancels(&self) -> Vec<String> {
        self.0.cancels.lock().unwrap().clone()
    }

    pub fn refunds(&self) -> Vec<RefundRequest> {
        self.0.refunds.lock().unwrap().clone()
    }

    pub fn checkouts(&self) -> Vec<CheckoutRequest> {
        self.0.checkouts.lock().unwrap().clone()
    }

    pub fn answer(&self, reference: &str, answer: Answer) -> &Self {
        self.0
            .answers
            .lock()
            .unwrap()
            .insert(reference.to_owned(), answer);
        self
    }

    pub fn known(&self, reference: &str, status: mild_pay::status::PaymentStatus) -> &Self {
        self.answer(reference, Answer::Status(GatewayStatus::Known(status)))
    }

    /// Calls block until [`release`](Self::release) hands out permits.
    pub fn gated(&self) -> &Self {
        *self.0.gate.lock().unwrap() = Some(Arc::new(Semaphore::new(0)));
        self
    }

    pub fn release(&self, calls: usize) {
        if let Some(gate) = self.0.gate.lock().unwrap().as_ref() {
            gate.add_permits(calls);
        }
    }

    pub fn with_delay(&self, delay: Duration) -> &Self {
        *self.0.delay.lock().unwrap() = delay;
        self
    }

    pub fn calls(&self) -> Vec<String> {
        self.0.calls.lock().unwrap().clone()
    }

    pub fn in_flight(&self) -> usize {
        self.0.in_flight.load(Ordering::SeqCst)
    }

    /// Highest number of simultaneous calls seen, across all clones.
    pub fn max_in_flight(&self) -> usize {
        self.0.max_in_flight.load(Ordering::SeqCst)
    }

    /// Waits until `n` calls are in flight (or panics after 5 s).
    pub async fn wait_in_flight(&self, n: usize) {
        for _ in 0..500 {
            if self.in_flight() >= n {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "expected {n} gateway call(s) in flight, have {}",
            self.in_flight()
        );
    }
}

struct InFlight<'a>(&'a Inner);
impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl Gateway for MockGateway {
    fn provider(&self) -> &str {
        &self.0.provider
    }

    async fn create_checkout(
        &self,
        req: &CheckoutRequest,
    ) -> Result<CheckoutSession, GatewayError> {
        self.0.checkouts.lock().unwrap().push(req.clone());
        if let Some(e) = self.0.checkout_answer.lock().unwrap().clone() {
            return Err(e);
        }
        Ok(CheckoutSession {
            provider_reference: format!("{}-{}", self.0.provider, req.reference),
            redirect_url: format!("https://pay.{}.test/{}", self.0.provider, req.reference),
        })
    }

    async fn status(&self, payment: &payment::Model) -> Result<GatewayStatus, GatewayError> {
        let inner = &*self.0;
        let now = inner.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        inner.max_in_flight.fetch_max(now, Ordering::SeqCst);
        let _guard = InFlight(inner);
        inner.calls.lock().unwrap().push(payment.reference.clone());

        let gate = inner.gate.lock().unwrap().clone();
        if let Some(gate) = gate {
            gate.acquire().await.unwrap().forget();
        }
        let delay = *inner.delay.lock().unwrap();
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }

        let answer = inner
            .answers
            .lock()
            .unwrap()
            .get(&payment.reference)
            .cloned();
        match answer {
            None => Ok(GatewayStatus::NotFound),
            Some(Answer::Status(s)) => Ok(s),
            Some(Answer::Error(e)) => Err(e),
            Some(Answer::Slow(d, s)) => {
                tokio::time::sleep(d).await;
                Ok(s)
            }
        }
    }

    async fn refund(
        &self,
        payment: &payment::Model,
        req: &RefundRequest,
    ) -> Result<RefundResult, GatewayError> {
        self.0.refunds.lock().unwrap().push(req.clone());
        let answer = self
            .0
            .refund_answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ok(RefundState::Succeeded));
        answer.map(|state| RefundResult {
            provider_refund_id: format!(
                "{}-refund-{}-{}",
                self.0.provider, payment.reference, req.refund_key
            ),
            state,
        })
    }

    async fn cancel_checkout(&self, payment: &payment::Model) -> Result<(), GatewayError> {
        self.0
            .cancels
            .lock()
            .unwrap()
            .push(payment.reference.clone());
        if self
            .0
            .paid_on_cancel
            .lock()
            .unwrap()
            .remove(&payment.reference)
        {
            self.known(&payment.reference, mild_pay::status::PaymentStatus::Paid);
            return Err(GatewayError::Rejected(
                "412: transaction is already settled".into(),
            ));
        }
        self.0
            .cancel_answers
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Ok(()))
    }
}
