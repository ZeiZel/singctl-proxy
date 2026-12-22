//! macOS-only Objective-C framework adapters (SystemExtensions activation and
//! NetworkExtension provider). Compiled only on macOS; never exercised by unit
//! tests in this environment (they use pure state machines in `netext_core`).

use crate::netext_core::ExtensionActivationStatus;

#[cfg(not(target_os = "macos"))]
pub fn activation_status() -> ExtensionActivationStatus {
    ExtensionActivationStatus {
        extension_id: crate::neetext::EXTENSION_ID.to_string(),
        phase: "failed".to_string(),
        label: "macOS system extension activation is supported only on macOS".to_string(),
    }
}

#[cfg(not(target_os = "macos"))]
pub fn request_activation() -> Result<ExtensionActivationStatus, String> {
    Err("macOS system extension activation is supported only on macOS".to_string())
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use crate::neetext::EXTENSION_ID;
    use crate::netext_core::{ActivationResult, ExtensionActivation};
    use objc2::ClassType;
    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2::runtime::{NSObject, NSObjectProtocol};
    use objc2::{define_class, msg_send};
    use objc2_foundation::{NSError, NSString};
    use objc2_system_extensions::{
        OSSystemExtensionManager, OSSystemExtensionProperties, OSSystemExtensionReplacementAction,
        OSSystemExtensionRequest, OSSystemExtensionRequestDelegate, OSSystemExtensionRequestResult,
    };
    use std::sync::{Mutex, OnceLock};

    fn state() -> &'static Mutex<ExtensionActivation> {
        static STATE: OnceLock<Mutex<ExtensionActivation>> = OnceLock::new();
        STATE.get_or_init(|| Mutex::new(ExtensionActivation::default()))
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[name = "SingctlSystemExtensionRequestDelegate"]
        #[ivars = ()]
        struct ExtensionRequestDelegate;

        unsafe impl NSObjectProtocol for ExtensionRequestDelegate {}

        unsafe impl OSSystemExtensionRequestDelegate for ExtensionRequestDelegate {
            #[unsafe(method(request:actionForReplacingExtension:withExtension:))]
            fn action(
                &self,
                _request: &OSSystemExtensionRequest,
                _existing: &OSSystemExtensionProperties,
                _ext: &OSSystemExtensionProperties,
            ) -> OSSystemExtensionReplacementAction {
                OSSystemExtensionReplacementAction::Replace
            }

            #[unsafe(method(requestNeedsUserApproval:))]
            fn needs_approval(&self, _request: &OSSystemExtensionRequest) {
                state().lock().unwrap().needs_user_approval();
            }

            #[unsafe(method(request:didFinishWithResult:))]
            fn finished(
                &self,
                _request: &OSSystemExtensionRequest,
                result: OSSystemExtensionRequestResult,
            ) {
                let mapped = if result == OSSystemExtensionRequestResult::Completed {
                    ActivationResult::Completed
                } else if result == OSSystemExtensionRequestResult::WillCompleteAfterReboot {
                    ActivationResult::WillCompleteAfterReboot
                } else {
                    ActivationResult::Unknown(result.0 as i64)
                };
                state().lock().unwrap().finish(mapped);
            }

            #[unsafe(method(request:didFailWithError:))]
            fn failed(&self, _request: &OSSystemExtensionRequest, error: &NSError) {
                let detail = format!(
                    "{} [{} {}]",
                    error.localizedDescription(),
                    error.domain(),
                    error.code()
                );
                state().lock().unwrap().fail(detail);
            }
        }
    );

    impl ExtensionRequestDelegate {
        fn new() -> Retained<Self> {
            unsafe { msg_send![Self::class(), new] }
        }
    }

    pub fn activation_status() -> ExtensionActivationStatus {
        state().lock().unwrap().status()
    }

    pub fn request_activation() -> Result<ExtensionActivationStatus, String> {
        let mut st = state().lock().unwrap();
        if !st.begin() {
            return Ok(st.status());
        }
        drop(st);
        let result = unsafe { submit_request() };
        if let Err(e) = result {
            state().lock().unwrap().fail(e.clone());
            return Err(e);
        }
        Ok(activation_status())
    }

    unsafe fn submit_request() -> Result<(), String> {
        let ident = NSString::from_str(EXTENSION_ID);
        let queue = dispatch2::DispatchQueue::main();
        let request =
            unsafe { OSSystemExtensionRequest::activationRequestForExtension_queue(&ident, queue) };
        let delegate = ExtensionRequestDelegate::new();
        // Apple's request delegate is a weak reference; keep the delegate
        // alive for the lifetime of the one-shot activation request.
        let proto: &ProtocolObject<dyn OSSystemExtensionRequestDelegate> =
            ProtocolObject::from_ref(&*delegate);
        unsafe {
            request.setDelegate(Some(proto));
        }
        let manager = unsafe { OSSystemExtensionManager::sharedManager() };
        unsafe {
            manager.submitRequest(&request);
        }
        std::mem::forget(delegate);
        std::mem::forget(request);
        Ok(())
    }
}

#[cfg(target_os = "macos")]
pub use imp::{activation_status, request_activation};
