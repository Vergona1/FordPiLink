//! Phone calls: the car's call buttons, and what a call does to the rest.

use std::sync::Arc;
use std::time::Duration;

use carlink_airplay::CarPlayHandle;
use carlink_core::{
    CallState, CallStatus, CarCallCommand, CoreEvent, EventBus, ServiceError, ServiceResult,
    Shutdown, SpeechAudio, SpeechKind, Telephony, ToastLevel,
};
use tokio::sync::{mpsc, watch};

/// How long "end this call and take the other" waits for the first to end.
const END_WAIT: Duration = Duration::from_secs(3);

/// A request from a wheel button or from the cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// The car's own call control.
    Car(CarCallCommand),
    /// The green button.
    AcceptButton,
    /// The red button.
    EndButton,
    /// The microphone mute button.
    MuteButton,
}

/// Works through call requests one after another.
pub async fn control(
    telephony: Arc<dyn Telephony>,
    events: EventBus,
    mut requests: mpsc::Receiver<Request>,
    mut shutdown: Shutdown,
) {
    loop {
        let request = tokio::select! {
            () = shutdown.wait() => return,
            request = requests.recv() => match request {
                Some(request) => request,
                None => return,
            },
        };
        if let Err(e) = perform(telephony.as_ref(), request).await {
            tracing::warn!(error = %e, "a call request from the car failed");
            events.toast(ToastLevel::Warning, e.message());
        }
    }
}

async fn perform(phone: &dyn Telephony, request: Request) -> ServiceResult<()> {
    let state = phone.watch_calls().borrow().clone();
    let in_call = state.status.is_in_call();
    match request {
        Request::Car(command) => car_command(phone, &state, command).await,
        Request::AcceptButton
            if state.status == CallStatus::Incoming || state.waiting.is_some() =>
        {
            phone.answer().await
        }
        Request::EndButton if in_call => end_one(phone, &state).await,
        Request::MuteButton if in_call => phone.set_muted(!state.muted).await,
        // Without a call the buttons have nothing to act on.
        Request::AcceptButton | Request::EndButton | Request::MuteButton => Ok(()),
    }
}

async fn end_one(phone: &dyn Telephony, state: &CallState) -> ServiceResult<()> {
    if state.waiting.is_some() {
        phone.reject_waiting().await
    } else {
        phone.hang_up().await
    }
}

async fn car_command(
    phone: &dyn Telephony,
    state: &CallState,
    command: CarCallCommand,
) -> ServiceResult<()> {
    match command {
        CarCallCommand::Dial(number) => phone.dial(&number).await,
        CarCallCommand::Accept { end_current } => {
            if end_current && state.waiting.is_some() {
                phone.hang_up().await?;
                // The backend must see the first call gone, or it would answer
                // while holding it.
                let mut calls = phone.watch_calls();
                let gone = calls.wait_for(|c| c.waiting.is_none());
                let now = match tokio::time::timeout(END_WAIT, gone).await {
                    Ok(Ok(now)) => now.status,
                    _ => return Err(ServiceError::timeout("the first call did not end")),
                };
                // Some phones connect the second call by themselves.
                if now == CallStatus::Active {
                    return Ok(());
                }
            }
            phone.answer().await
        }
        CarCallCommand::End { all: true } => match phone.hang_up_all().await {
            Err(ServiceError::NotSupported(_)) => phone.hang_up().await,
            other => other,
        },
        CarCallCommand::End { all: false } => end_one(phone, state).await,
        CarCallCommand::Swap | CarCallCommand::Hold(_) => phone.swap_calls().await,
        CarCallCommand::Mute(muted) => phone.set_muted(muted).await,
        CarCallCommand::Dtmf(digit) => phone.send_dtmf(&digit.to_string()).await,
        CarCallCommand::Voicemail => Err(ServiceError::not_supported(
            "Voicemail cannot be called from here",
        )),
        CarCallCommand::Redial => Err(ServiceError::not_supported("Redial is not available")),
        CarCallCommand::Merge => Err(ServiceError::not_supported("Calls cannot be joined here")),
    }
}

/// Tells the car about the start and the end of every call, and pauses the
/// players when the call's sound does not go through the car (then nothing
/// else would).
pub async fn follow(
    mut calls: watch::Receiver<CallState>,
    carplay: CarPlayHandle,
    events: EventBus,
    bridge_audio: bool,
    mut shutdown: Shutdown,
) {
    let mut in_call = false;
    let mut paused = false;
    loop {
        let now = calls.borrow_and_update().status.is_in_call();
        if now != in_call {
            in_call = now;
            if let Err(e) = carplay.set_phone_call_active(now).await {
                tracing::debug!(error = %e, "the car was not told about the call");
            }
            let through_car = bridge_audio && carplay.is_available(SpeechKind::Telephony);
            if now && !through_car {
                paused = true;
                events.publish(CoreEvent::MediaInterrupted(true));
            } else if !now && std::mem::take(&mut paused) {
                events.publish(CoreEvent::MediaInterrupted(false));
            }
        }
        tokio::select! {
            () = shutdown.wait() => return,
            changed = calls.changed() => if changed.is_err() {
                return;
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use carlink_core::{Contact, WaitingCall};
    use std::sync::Mutex;

    struct Phone {
        did: Mutex<Vec<String>>,
        state: watch::Sender<CallState>,
    }

    impl Phone {
        fn new(status: CallStatus, waiting: bool) -> Self {
            let state = CallState {
                status,
                waiting: waiting.then(WaitingCall::default),
                ..CallState::default()
            };
            Self {
                did: Mutex::default(),
                state: watch::channel(state).0,
            }
        }
        fn note(&self, what: impl Into<String>) -> ServiceResult<()> {
            self.did.lock().unwrap().push(what.into());
            Ok(())
        }
    }

    #[async_trait]
    impl Telephony for Phone {
        async fn dial(&self, number: &str) -> ServiceResult<()> {
            self.note(format!("dial {number}"))
        }
        async fn answer(&self) -> ServiceResult<()> {
            self.note("answer")
        }
        async fn hang_up(&self) -> ServiceResult<()> {
            self.state.send_modify(|s| {
                // The waiting call becomes the ringing one.
                s.status = if s.waiting.take().is_some() {
                    CallStatus::Incoming
                } else {
                    CallStatus::Idle
                };
            });
            self.note("hang up")
        }
        async fn reject_waiting(&self) -> ServiceResult<()> {
            self.note("reject waiting")
        }
        async fn send_dtmf(&self, digits: &str) -> ServiceResult<()> {
            self.note(format!("dtmf {digits}"))
        }
        async fn set_muted(&self, muted: bool) -> ServiceResult<()> {
            self.note(format!("mute {muted}"))
        }
        async fn call_state(&self) -> ServiceResult<CallState> {
            Ok(self.state.borrow().clone())
        }
        fn watch_calls(&self) -> watch::Receiver<CallState> {
            self.state.subscribe()
        }
        async fn find_contacts(&self, _: &str, _: usize) -> ServiceResult<Vec<Contact>> {
            Ok(Vec::new())
        }
    }

    async fn after(status: CallStatus, waiting: bool, request: Request) -> Vec<String> {
        let phone = Phone::new(status, waiting);
        perform(&phone, request).await.unwrap();
        phone.did.into_inner().unwrap()
    }

    #[tokio::test]
    async fn the_car_controls_calls() {
        use CallStatus::{Active, Idle, Incoming};
        use CarCallCommand as C;
        let car = Request::Car;
        for (status, waiting, request, want) in [
            (
                Active,
                true,
                car(C::Accept { end_current: true }),
                vec!["hang up", "answer"],
            ),
            (
                Active,
                true,
                car(C::Accept { end_current: false }),
                vec!["answer"],
            ),
            // Nothing to end first: a ringing call must not be hung up.
            (
                Incoming,
                false,
                car(C::Accept { end_current: true }),
                vec!["answer"],
            ),
            (
                Active,
                true,
                car(C::End { all: false }),
                vec!["reject waiting"],
            ),
            // This backend has no "end all".
            (Active, false, car(C::End { all: true }), vec!["hang up"]),
            (Active, false, car(C::Dtmf('5')), vec!["dtmf 5"]),
            (Incoming, false, Request::AcceptButton, vec!["answer"]),
            (Active, false, Request::MuteButton, vec!["mute true"]),
            (Idle, false, Request::AcceptButton, vec![]),
            (Idle, false, Request::EndButton, vec![]),
        ] {
            assert_eq!(
                after(status, waiting, request.clone()).await,
                want,
                "{request:?}"
            );
        }
        let phone = Phone::new(Idle, false);
        let err = perform(&phone, car(C::Redial)).await.unwrap_err();
        assert_eq!(err.kind(), "not_supported");
    }
}
