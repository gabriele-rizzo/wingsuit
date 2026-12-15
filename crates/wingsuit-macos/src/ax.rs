//! Thin, safe-ish wrapper over the macOS Accessibility API (AXUIElement).

use std::ffi::c_void;

use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFType, CFTypeID, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::string::{CFString, CFStringRef};
use core_foundation::{declare_TCFType, impl_TCFType};
use core_graphics::geometry::{CGPoint, CGSize};

#[repr(C)]
pub struct __AXUIElement(c_void);
pub type AXUIElementRef = *const __AXUIElement;

type AXError = i32;
const AX_SUCCESS: AXError = 0;
const AX_VALUE_CGPOINT: u32 = 1;
const AX_VALUE_CGSIZE: u32 = 2;
const AX_VALUE_AXERROR: u32 = 5;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXUIElementGetTypeID() -> CFTypeID;
    fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
    fn AXUIElementCreateSystemWide() -> AXUIElementRef;
    fn AXUIElementCopyAttributeValue(el: AXUIElementRef, attr: CFStringRef, value: *mut CFTypeRef) -> AXError;
    fn AXUIElementCopyMultipleAttributeValues(el: AXUIElementRef, attrs: CFArrayRef, options: u32, values: *mut CFArrayRef) -> AXError;
    fn AXUIElementSetAttributeValue(el: AXUIElementRef, attr: CFStringRef, value: CFTypeRef) -> AXError;
    fn AXUIElementPerformAction(el: AXUIElementRef, action: CFStringRef) -> AXError;
    fn AXUIElementGetPid(el: AXUIElementRef, pid: *mut i32) -> AXError;
    fn AXUIElementSetMessagingTimeout(el: AXUIElementRef, seconds: f32) -> AXError;
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> bool;
    fn AXValueGetTypeID() -> CFTypeID;
    fn AXValueGetType(value: CFTypeRef) -> u32;
    fn AXValueGetValue(value: CFTypeRef, kind: u32, out: *mut c_void) -> bool;
    static kAXTrustedCheckOptionPrompt: CFStringRef;
}

declare_TCFType!(AxElement, AXUIElementRef);
impl_TCFType!(AxElement, AXUIElementRef, AXUIElementGetTypeID);

/// Whether this process may use the Accessibility API. With `prompt`, macOS
/// shows its "allow accessibility" dialog when it may not.
pub fn trusted(prompt: bool) -> bool {
    unsafe {
        let key = CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt);
        let opts = CFDictionary::from_CFType_pairs(&[(key, CFBoolean::from(prompt))]);
        AXIsProcessTrustedWithOptions(opts.as_concrete_TypeRef())
    }
}

fn ax_err(code: AXError) -> anyhow::Error {
    let what = match code {
        -25200 => "failure",
        -25201 => "illegal argument",
        -25202 => "invalid element (it went away)",
        -25204 => "cannot complete (the app didn't answer)",
        -25205 => "attribute unsupported",
        -25206 => "action unsupported",
        -25211 => "API disabled: give this app Accessibility access",
        -25212 => "no value",
        _ => "error",
    };
    anyhow::anyhow!("accessibility {what} ({code})")
}

/// A value read from an element.
pub enum Value {
    Str(String),
    Bool(bool),
    Point(CGPoint),
    Size(CGSize),
    Element(AxElement),
    Elements(Vec<AxElement>),
    Other,
}

impl Value {
    fn from_cf(v: CFType) -> Option<Value> {
        unsafe {
            let tid = v.type_of();
            if tid == AXValueGetTypeID() {
                let raw = v.as_CFTypeRef();
                return match AXValueGetType(raw) {
                    AX_VALUE_CGPOINT => {
                        let mut p = CGPoint::new(0.0, 0.0);
                        AXValueGetValue(raw, AX_VALUE_CGPOINT, &mut p as *mut _ as *mut c_void).then_some(Value::Point(p))
                    }
                    AX_VALUE_CGSIZE => {
                        let mut s = CGSize::new(0.0, 0.0);
                        AXValueGetValue(raw, AX_VALUE_CGSIZE, &mut s as *mut _ as *mut c_void).then_some(Value::Size(s))
                    }
                    // A missing attribute in a multiple-attribute read.
                    AX_VALUE_AXERROR => None,
                    _ => Some(Value::Other),
                };
            }
        }
        if let Some(s) = v.downcast::<CFString>() {
            return Some(Value::Str(s.to_string()));
        }
        if let Some(b) = v.downcast::<CFBoolean>() {
            return Some(Value::Bool(b.into()));
        }
        if let Some(e) = v.downcast::<AxElement>() {
            return Some(Value::Element(e));
        }
        if let Some(arr) = v.downcast::<CFArray>() {
            let items = arr
                .iter()
                .filter_map(|p| unsafe { CFType::wrap_under_get_rule(*p as CFTypeRef) }.downcast::<AxElement>())
                .collect();
            return Some(Value::Elements(items));
        }
        // Numbers (e.g. AXValue of a slider or checkbox) as text.
        if let Some(n) = v.downcast::<core_foundation::number::CFNumber>() {
            return Some(Value::Str(n.to_f64().map(|f| if f.fract() == 0.0 { format!("{}", f as i64) } else { format!("{f}") }).unwrap_or_default()));
        }
        Some(Value::Other)
    }

    pub fn str(self) -> Option<String> {
        match self {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn bool(self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(b),
            _ => None,
        }
    }

    pub fn element(self) -> Option<AxElement> {
        match self {
            Value::Element(e) => Some(e),
            _ => None,
        }
    }

    pub fn elements(self) -> Vec<AxElement> {
        match self {
            Value::Elements(v) => v,
            _ => Vec::new(),
        }
    }
}

impl AxElement {
    pub fn application(pid: i32) -> AxElement {
        unsafe { AxElement::wrap_under_create_rule(AXUIElementCreateApplication(pid)) }
    }

    pub fn system_wide() -> AxElement {
        unsafe { AxElement::wrap_under_create_rule(AXUIElementCreateSystemWide()) }
    }

    pub fn pid(&self) -> i32 {
        let mut pid = 0;
        unsafe { AXUIElementGetPid(self.0, &mut pid) };
        pid
    }

    /// How long to wait for an app to answer (on the system-wide element:
    /// for every app).
    pub fn set_timeout(&self, seconds: f32) {
        unsafe { AXUIElementSetMessagingTimeout(self.0, seconds) };
    }

    pub fn attr(&self, name: &str) -> Option<Value> {
        let key = CFString::new(name);
        let mut out: CFTypeRef = std::ptr::null();
        let err = unsafe { AXUIElementCopyAttributeValue(self.0, key.as_concrete_TypeRef(), &mut out) };
        if err != AX_SUCCESS || out.is_null() {
            return None;
        }
        Value::from_cf(unsafe { CFType::wrap_under_create_rule(out) })
    }

    pub fn string(&self, name: &str) -> Option<String> {
        self.attr(name).and_then(Value::str)
    }

    pub fn boolean(&self, name: &str) -> Option<bool> {
        self.attr(name).and_then(Value::bool)
    }

    pub fn children(&self, name: &str) -> Vec<AxElement> {
        self.attr(name).map(Value::elements).unwrap_or_default()
    }

    /// Several attributes in one round trip to the app.
    pub fn attrs(&self, names: &CFArray<CFString>) -> Vec<Option<Value>> {
        let mut out: CFArrayRef = std::ptr::null();
        let err = unsafe { AXUIElementCopyMultipleAttributeValues(self.0, names.as_concrete_TypeRef(), 0, &mut out) };
        let n = names.len() as usize;
        if err != AX_SUCCESS || out.is_null() {
            return (0..n).map(|_| None).collect();
        }
        let arr: CFArray = unsafe { CFArray::wrap_under_create_rule(out) };
        let mut values: Vec<Option<Value>> = arr.iter().map(|p| Value::from_cf(unsafe { CFType::wrap_under_get_rule(*p as CFTypeRef) })).collect();
        values.resize_with(n, || None);
        values
    }

    pub fn set_bool(&self, name: &str, value: bool) -> anyhow::Result<()> {
        let key = CFString::new(name);
        let v = CFBoolean::from(value);
        let err = unsafe { AXUIElementSetAttributeValue(self.0, key.as_concrete_TypeRef(), v.as_CFTypeRef()) };
        if err == AX_SUCCESS { Ok(()) } else { Err(ax_err(err)) }
    }

    pub fn set_string(&self, name: &str, value: &str) -> anyhow::Result<()> {
        let key = CFString::new(name);
        let v = CFString::new(value);
        let err = unsafe { AXUIElementSetAttributeValue(self.0, key.as_concrete_TypeRef(), v.as_CFTypeRef()) };
        if err == AX_SUCCESS { Ok(()) } else { Err(ax_err(err)) }
    }

    pub fn perform(&self, action: &str) -> anyhow::Result<()> {
        let a = CFString::new(action);
        let err = unsafe { AXUIElementPerformAction(self.0, a.as_concrete_TypeRef()) };
        if err == AX_SUCCESS { Ok(()) } else { Err(ax_err(err)) }
    }

    /// A number that is the same for the same element across reads (for
    /// stable ids).
    pub fn hash(&self) -> u64 {
        unsafe { core_foundation::base::CFHash(self.as_CFTypeRef()) as u64 }
    }
}