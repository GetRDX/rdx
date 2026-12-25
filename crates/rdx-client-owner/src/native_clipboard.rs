use rdx_control::client_owner::{wire::*, AttemptKey, WindowBinding};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{oneshot, OwnedSemaphorePermit, Semaphore};

type Sink = Arc<dyn Fn(ParentEvent) -> Result<(), ()> + Send + Sync>;
struct Pending {
    attempt: AttemptKey,
    window: WindowBinding,
    id: NativeOperationId,
    reading: bool,
    done: oneshot::Sender<NativeCompletion>,
    _permit: OwnedSemaphorePermit,
}
#[derive(Clone)]
pub struct Broker {
    pending: Arc<Mutex<Option<Pending>>>,
    access: Arc<Semaphore>,
    emit: Sink,
}
#[derive(Clone)]
pub struct Endpoint {
    broker: Broker,
    attempt: AttemptKey,
    pub window: Arc<OnceLock<WindowBinding>>,
}
impl Broker {
    pub fn new(access: Arc<Semaphore>, emit: Sink) -> Self {
        Self {
            pending: Arc::new(Mutex::new(None)),
            access,
            emit,
        }
    }
    pub fn endpoint(&self, attempt: AttemptKey) -> Endpoint {
        Endpoint {
            broker: self.clone(),
            attempt,
            window: Arc::new(OnceLock::new()),
        }
    }
    #[allow(clippy::result_unit_err)]
    pub fn complete(
        &self,
        attempt: AttemptKey,
        window: WindowBinding,
        result: NativeCompletion,
    ) -> Result<(), ()> {
        let mut pending = self.pending.lock().map_err(|_| ())?;
        let Some(active) = pending.as_ref() else {
            return Err(());
        };
        if active.attempt != attempt
            || active.window != window
            || active.id != *result.id()
            || active.reading != result.is_read()
        {
            return Err(());
        }
        let active = pending.take().ok_or(())?;
        let _ = active.done.send(result);
        Ok(())
    }
}
impl Endpoint {
    #[allow(clippy::result_unit_err)]
    pub fn start(&self, request: NativeRequest) -> Result<oneshot::Receiver<NativeCompletion>, ()> {
        let window = *self.window.get().ok_or(())?;
        let permit = self
            .broker
            .access
            .clone()
            .try_acquire_owned()
            .map_err(|_| ())?;
        let mut pending = self.broker.pending.lock().map_err(|_| ())?;
        if pending.is_some() {
            return Err(());
        }
        let (done, receive) = oneshot::channel();
        *pending = Some(Pending {
            attempt: self.attempt,
            window,
            id: request.id().clone(),
            reading: matches!(request, NativeRequest::Read { .. }),
            done,
            _permit: permit,
        });
        if (self.broker.emit)(ParentEvent::NativeClipboard {
            attempt: self.attempt,
            window,
            request,
        })
        .is_err()
        {
            self.broker.access.close();
            return Err(());
        }
        Ok(receive)
    }
    #[allow(clippy::result_unit_err)]
    pub fn cancel(&self, id: NativeOperationId) -> Result<(), ()> {
        (self.broker.emit)(ParentEvent::NativeClipboard {
            attempt: self.attempt,
            window: *self.window.get().ok_or(())?,
            request: NativeRequest::Cancel { id },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn binding() -> (AttemptKey, WindowBinding) {
        let key = serde_json::from_value(
            serde_json::json!({"owner":"01".repeat(32), "request":"02".repeat(32), "number":1}),
        )
        .unwrap();
        let window =
            serde_json::from_value(serde_json::json!({"window":"03".repeat(32),"renderer":1}))
                .unwrap();
        (key, window)
    }
    #[test]
    fn late_completion_releases_only_the_matching_native_lease_after_session_drop() {
        let access = Arc::new(Semaphore::new(1));
        let broker = Broker::new(access.clone(), Arc::new(|_| Ok(())));
        let (attempt, window) = binding();
        let endpoint = broker.endpoint(attempt);
        endpoint.window.set(window).unwrap();
        let id = NativeOperationId::parse(&"04".repeat(16)).unwrap();
        let request = NativeRequest::Write {
            id: id.clone(),
            deadline_ns: "200".into(),
            text: ClipboardText::from_text("fixture").unwrap(),
        };
        let receive = endpoint.start(request.clone()).unwrap();
        drop(receive);
        endpoint.cancel(id.clone()).unwrap();
        assert_eq!(access.available_permits(), 0);
        assert!(endpoint.start(request.clone()).is_err());
        assert!(broker
            .complete(attempt, window, NativeCompletion::NoText { id: id.clone() })
            .is_err());
        let mut stale_window = window;
        stale_window.renderer.0 += 1;
        assert!(broker
            .complete(
                attempt,
                stale_window,
                NativeCompletion::Written { id: id.clone() }
            )
            .is_err());
        assert_eq!(access.available_permits(), 0);
        broker
            .complete(
                attempt,
                window,
                NativeCompletion::QuiescedUnknown { id: id.clone() },
            )
            .unwrap();
        assert_eq!(access.available_permits(), 1);
        assert!(broker
            .complete(attempt, window, NativeCompletion::Written { id })
            .is_err());
        assert!(endpoint.start(request).is_ok());
    }
}
