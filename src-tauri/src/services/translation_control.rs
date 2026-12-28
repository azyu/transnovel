use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(desktop)]
use uuid::Uuid;

pub trait TranslationEvents: Send + Sync {
    fn emit<T: Serialize + Clone>(&self, name: &str, payload: T) -> Result<(), String>;
}

impl<R: tauri::Runtime> TranslationEvents for tauri::AppHandle<R> {
    fn emit<T: Serialize + Clone>(&self, name: &str, payload: T) -> Result<(), String> {
        tauri::Emitter::emit(self, name, payload).map_err(|error| error.to_string())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    Desktop,
    #[cfg(desktop)]
    Browser(Uuid),
    Dictionary,
    Maintenance,
}

pub enum Control {
    Pause,
    Resume,
    Stop,
}

// Both transports use the same pause and stop flags. Change ownership and flags together.
#[derive(Clone, Default)]
pub struct TranslationGate(Arc<Inner>);

#[derive(Default)]
struct Inner {
    owner: Mutex<Option<Owner>>,
    paused: AtomicBool,
    stopped: AtomicBool,
}

pub struct Job {
    pub gate: TranslationGate,
}

impl TranslationGate {
    pub fn begin(&self, owner: Owner) -> Result<Job, &'static str> {
        let mut current = self.0.owner.lock().unwrap();
        if current.is_some() {
            return Err("번역, 사전 후보 추출 또는 앱 관리 작업이 진행 중입니다.");
        }
        *current = Some(owner);
        self.0.stopped.store(false, Ordering::SeqCst);
        self.0.paused.store(false, Ordering::SeqCst);
        Ok(Job { gate: self.clone() })
    }

    /// Whether a reset or an app update holds the gate.
    #[cfg(desktop)]
    pub fn in_maintenance(&self) -> bool {
        *self.0.owner.lock().unwrap() == Some(Owner::Maintenance)
    }

    pub fn stopped(&self) -> bool {
        self.0.stopped.load(Ordering::SeqCst)
    }

    pub fn paused(&self) -> bool {
        self.0.paused.load(Ordering::SeqCst)
    }

    pub fn control(&self, owner: Owner, action: Control) -> Result<(), &'static str> {
        let current = self.0.owner.lock().unwrap();
        if *current != Some(owner) {
            return Err("번역을 시작한 창에서만 제어할 수 있습니다.");
        }
        if matches!(action, Control::Stop) {
            self.0.stopped.store(true, Ordering::SeqCst);
        }
        self.0
            .paused
            .store(matches!(action, Control::Pause), Ordering::SeqCst);
        Ok(())
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        *self.gate.0.owner.lock().unwrap() = None;
    }
}

#[cfg(all(test, desktop))]
mod tests {
    use super::*;

    #[test]
    fn only_the_active_job_can_control_translation_and_drop_releases_it() {
        let gate = TranslationGate::default();
        let web = Owner::Browser(Uuid::new_v4());
        let other = Owner::Browser(Uuid::new_v4());
        let job = gate.begin(web).unwrap();
        gate.control(web, Control::Pause).unwrap();
        assert!(gate.begin(Owner::Desktop).is_err());
        assert!(gate.begin(Owner::Dictionary).is_err());
        assert!(gate.begin(Owner::Maintenance).is_err());
        assert!(gate.control(other, Control::Resume).is_err());
        assert!(gate.control(Owner::Desktop, Control::Stop).is_err());
        assert!(gate.paused() && !gate.stopped());
        gate.control(web, Control::Resume).unwrap();
        assert!(!gate.paused());
        gate.control(web, Control::Stop).unwrap();
        assert!(gate.stopped());
        assert!(gate.begin(other).is_err());
        drop(job);
        let _desktop = gate.begin(Owner::Desktop).unwrap();
        assert!(gate.control(web, Control::Stop).is_err());
        assert!(!gate.paused() && !gate.stopped());
    }
}
