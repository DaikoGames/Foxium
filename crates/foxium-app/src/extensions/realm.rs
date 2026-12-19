//! G6.4: a JavaScript context of the browser's own, for an extension.
//!
//! A content script runs in the page's world, because Servo 0.8 has no isolated
//! worlds. An extension also needs a place that is **not** a page: to run a
//! background script, to hold `runtime.onMessage` listeners and to keep state
//! while no tab shows the extension. This module is that place.
//!
//! It is SpiderMonkey through the same `mozjs` crate Servo uses. A realm is a
//! global object of its own: no `window`, no `document`, no page. Its only way
//! to reach the browser is the `chrome.*` prelude, whose calls are drained by
//! Rust after each script.
//!
//! # The engine and the context
//!
//! `mozjs::rust::JSEngine` and `mozjs::rust::Runtime` are thread-bound and may
//! exist once at a time: creating a second `Runtime` on the same thread crashes
//! inside `js::NewContext`. The browser therefore owns **one engine and one
//! context per thread**, and each extension owns a **global object (realm)** in
//! it. Two extensions never share a global, so no script of one can reach a
//! name of the other.
//!
//! Servo's own engine lives in the engine host process, so the two never meet.
//!
//! # Thread affinity
//!
//! SpiderMonkey contexts are not `Send`. Realms are created, used and destroyed
//! on the GTK main thread, which owns the engine.

use std::cell::Cell;
use std::ptr;

use mozjs::gc::Handle;
use mozjs::glue::{
    CreateJobQueue, DeleteJobQueue, JobQueueTraps, RustJobQueue, JS_DequeueNextMicroTask,
};
use mozjs::jsapi::{
    GetExecutionGlobalFromJSMicroTask, HasAnyMicroTasks, JSContext as RawJSContext, JSObject,
    JSMicroTask, JSTracer, JobQueue as RawJobQueue, JobQueueIsEmpty, MutableHandleObject,
    RunJSMicroTask, ToMaybeWrappedJSMicroTask, Value,
};
use mozjs::jsval::UndefinedValue;
use mozjs::rooted;
use mozjs::rust::wrappers2::JS_NewGlobalObject;
use mozjs::rust::{
    CompileOptionsWrapper, JSEngine, JSEngineError, RealmOptions, Runtime, SIMPLE_GLOBAL_CLASS,
    evaluate_script,
};

thread_local! {
    /// The engine of this thread, started once and kept while the thread lives.
    /// Dropping it calls `JS_ShutDown`, which frees the state of every context.
    static ENGINE: std::cell::RefCell<Option<JSEngine>> = const {
        std::cell::RefCell::new(None)
    };
    /// The one context of this thread. Every realm of every extension lives in
    /// it, and each realm has its own global object.
    static CONTEXT: std::cell::RefCell<Option<Runtime>> = const {
        std::cell::RefCell::new(None)
    };
    /// The job queue of the context above. It is created before any global
    /// object and lives until the context is gone.
    static JOB_QUEUE: Cell<*mut RustJobQueue> = const { Cell::new(ptr::null_mut()) };
    /// Whether a microtask checkpoint already runs on this thread. A job that
    /// queues another job must not start a second checkpoint.
    static DRAINING: Cell<bool> = const { Cell::new(false) };
}

/// Starts the JavaScript engine and its context on this thread, or says why it
/// cannot start. A second call does nothing.
pub fn start() -> Result<(), String> {
    ENGINE.with(|engine_slot| {
        let mut engine_slot = engine_slot.borrow_mut();
        if engine_slot.is_some() {
            return Ok(());
        }
        match JSEngine::init() {
            Ok(engine) => {
                let mut context = Runtime::new(engine.handle());
                // G6.4.1: a promise reaction needs a **job queue**, and the
                // queue must belong to the embedder. Without one,
                // `js::GetIncumbentGlobalRepresentative` reads `cx->jobQueue`
                // (null) while it records a reaction, and
                // `Promise.resolve(1).then(…)` faults. The internal queue of
                // SpiderMonkey cannot be used here: it must be installed before
                // self-hosting starts, which `Runtime::new` already did. So the
                // context gets its own queue, exactly as Servo gives one to its
                // runtime (see `docs/G6_4_1_SPIDERMONKEY_PROMISES.md`).
                let queue = unsafe { CreateJobQueue(&JOB_QUEUE_TRAPS) };
                if queue.is_null() {
                    return Err("the JavaScript engine made no job queue".to_string());
                }
                unsafe { mozjs::rust::wrappers2::SetJobQueue(context.cx(), queue as *mut RawJobQueue) };
                JOB_QUEUE.with(|slot| slot.set(queue));
                CONTEXT.with(|context_slot| {
                    *context_slot.borrow_mut() = Some(context);
                });
                *engine_slot = Some(engine);
                Ok(())
            }
            // Another part of this process owns the engine. Say so instead of
            // running a second engine that cannot exist.
            Err(JSEngineError::AlreadyInitialized) => {
                Err("the JavaScript engine was already started in this process".to_string())
            }
            Err(other) => Err(format!("the JavaScript engine did not start: {other:?}")),
        }
    })
}

/// Shuts the engine down. Every realm must be gone first.
///
/// Only for quitting the browser and for a test that owns the whole process.
pub fn shutdown() {
    CONTEXT.with(|slot| {
        let context = slot.borrow_mut().take();
        drop(context);
    });
    // Only after the context is gone: the queue belongs to it.
    let queue = JOB_QUEUE.with(|slot| slot.replace(ptr::null_mut()));
    if !queue.is_null() {
        unsafe { DeleteJobQueue(queue) };
    }
    ENGINE.with(|slot| {
        let engine = slot.borrow_mut().take();
        drop(engine);
    });
}

/// Whether this thread has an engine.
pub fn is_started() -> bool {
    ENGINE.with(|slot| slot.borrow().is_some())
}

/// Runs `body` with the context of this thread.
fn with_context<T>(body: impl FnOnce(&mut mozjs::context::JSContext) -> T) -> Result<T, String> {
    CONTEXT.with(|slot| match slot.try_borrow_mut() {
        Ok(mut slot) => match slot.as_mut() {
            Some(context) => Ok(body(context.cx())),
            None => Err("the JavaScript context is not available".to_string()),
        },
        // A call that needs the context while a script runs would borrow it
        // twice. No such call exists: Rust is called only between scripts.
        Err(_) => Err("the JavaScript context is busy".to_string()),
    })
}

/// One extension's execution context: a global object that is not a page.
pub struct Realm {
    /// The global object, kept alive by a rooted vector created before it. It is
    /// declared first so it is dropped first.
    keep: mozjs::rust::RootedObjectVectorWrapper,
    /// The same object as a plain pointer, for the calls that want a handle.
    global_ptr: *mut JSObject,
    /// The extension this context belongs to.
    pub id: String,
    /// The scripts that already ran here, by name.
    pub loaded: Vec<String>,
}

impl Realm {
    /// Creates a context with a fresh global object.
    ///
    /// The global has the standard classes of a plain JavaScript global:
    /// `Object`, `Array`, `JSON`, `Promise`, `Error`. It has no `window`, no
    /// `document` and no DOM object of any kind.
    pub fn new(id: &str) -> Result<Realm, String> {
        if !is_started() {
            return Err("the JavaScript engine is not started".to_string());
        }
        let (keep, global_ptr) = with_context(|context| unsafe {
            let hook = mozjs::jsapi::OnNewGlobalHookOption::DontFireOnNewGlobalHook;
            let options = RealmOptions::default();
            rooted!(&in(context) let global = JS_NewGlobalObject(
                context,
                &SIMPLE_GLOBAL_CLASS,
                ptr::null_mut(),
                hook,
                &*options,
            ));
            let global_ptr = global.get();
            let keep = mozjs::rust::RootedObjectVectorWrapper::new(context);
            if !global_ptr.is_null() {
                keep.append(global_ptr);
            }
            (keep, global_ptr)
        })?;
        if global_ptr.is_null() {
            return Err("the global object of the extension context was not made".to_string());
        }
        Ok(Realm {
            keep,
            global_ptr,
            id: id.to_string(),
            loaded: Vec::new(),
        })
    }

    /// Runs `script` for its side effects and answers the message of its throw,
    /// if it threw. The evaluation carries the error through the same wrapper as
    /// [`Realm::evaluate`], so a script error reads as a Rust error.
    pub fn run(&mut self, script: &str) -> Result<(), String> {
        let text = self.evaluate(script)?;
        if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(&text)
            && let Some(serde_json::Value::String(message)) = map.get("error")
        {
            return Err(message.clone());
        }
        Ok(())
    }

    /// Runs `script` once, by name: a background script that ran again would
    /// register its listeners twice.
    pub fn load(&mut self, name: &str, script: &str) -> Result<(), String> {
        if self.loaded.iter().any(|done| done == name) {
            return Ok(());
        }
        self.run(script)?;
        self.loaded.push(name.to_string());
        Ok(())
    }

    /// Runs `script` and answers the JSON text of its completion value, so a
    /// structured value crosses back to Rust. `undefined` becomes `null`, and a
    /// script that throws answers `{"error": "..."}`.
    ///
    /// The text crosses as an array of UTF-16 code units. The string encoding
    /// functions of this binding crash in this build, and an array of numbers
    /// needs no string API at all. See `docs/G6_4_INVESTIGATION.md`.
    pub fn evaluate(&mut self, script: &str) -> Result<String, String> {
        // `eval` answers the completion value of the statements, so `1 + 1` is
        // `2` and `var x = 1;` is `undefined`, as in a page's console. The
        // program stays at the top level, so a `var` or a `function` of a
        // background script stays in the global of the extension.
        let quoted = serde_json::to_string(script).unwrap_or_else(|_| "\"\"".to_string());
        let wrapped = format!(
            "var __foxium_units;\n\
             try {{\n\
               var __foxium_out = eval({quoted});\n\
               var __foxium_text = (__foxium_out === undefined) ? 'null' : JSON.stringify(__foxium_out);\n\
               if (typeof __foxium_text !== 'string') {{ __foxium_text = 'null'; }}\n\
               __foxium_units = __foxium_text.split('').map(function (c) {{ return c.charCodeAt(0); }});\n\
             }} catch (__foxium_error) {{\n\
               __foxium_units = ('{{\"error\":' + JSON.stringify(String(__foxium_error)) + '}}')\n\
                 .split('').map(function (c) {{ return c.charCodeAt(0); }});\n\
             }}\n\
             __foxium_units;"
        );
        self.evaluate_raw(&wrapped)
    }

    /// Calls a function of this realm with one argument: the JSON text of a
    /// value. Answers the text that the function returns, if it returns text.
    ///
    /// This is the way a browser event or a message reaches a listener of the
    /// extension, and the way its response comes back.
    pub fn call_text(&mut self, function: &str, json: &str) -> Result<Option<String>, String> {
        let argument = serde_json::to_string(json).unwrap_or_else(|_| "\"null\"".to_string());
        let answer = self.evaluate(&format!(
            "typeof {function} === 'function' ? {function}({argument}) : undefined"
        ))?;
        match serde_json::from_str::<serde_json::Value>(&answer) {
            Ok(serde_json::Value::String(text)) => Ok(Some(text)),
            _ => Ok(None),
        }
    }

    /// Compiles and runs `script`, then reads the returned array of code units
    /// as text. Any other value answers an empty text.
    fn evaluate_raw(&mut self, script: &str) -> Result<String, String> {
        let mut global = self.global_ptr;
        with_context(|context| unsafe {
            let handle = Handle::from_marked_location(&mut global);
            // The realm is entered **before** the script runs, not after it.
            // Without it the context has no incumbent global, and a script that
            // reaches `await` crashes inside `NewReactionRecord` instead of
            // making a promise (seen with a real MV2 background script).
            let mut realm = mozjs::realm::AutoRealm::new_from_handle(context, handle);
            rooted!(&in(realm) let mut value = UndefinedValue());
            let options = CompileOptionsWrapper::new(&mut realm, c"extension".to_owned(), 1);
            match evaluate_script(&mut realm, handle, script, value.handle_mut(), options) {
                Ok(()) => {}
                Err(()) => return Err("the script threw".to_string()),
            }
            // Promise callbacks are jobs. They run here, on this thread, and
            // before the answer is read, so a listener that answers from a
            // `.then` has already answered when the script returns.
            drain_jobs(&mut realm);
            let text = read_units(&mut realm, value.handle());
            Ok(text)
        })?
    }
}

impl Drop for Realm {
    fn drop(&mut self) {
        // The rooted vector of the global goes with the realm; the global object
        // itself is collected by the engine.
        let _ = &self.keep;
    }
}

/// How the engine asks us for the host-defined data of a job. Extension scripts
/// need none, so every answer is `null` and `true`.
///
/// The engine calls these while it records a promise reaction. They must not
/// throw and must not run JavaScript.
static JOB_QUEUE_TRAPS: JobQueueTraps = JobQueueTraps {
    getHostDefinedData: Some(get_host_defined_data),
    getHostDefinedGlobal: Some(get_host_defined_global),
    runJobs: Some(run_jobs),
    traceNonGCThingMicroTask: Some(trace_non_gc_thing_micro_task),
};

unsafe extern "C" fn get_host_defined_data(
    cx: *mut RawJSContext,
    incumbent_global: MutableHandleObject,
    host_defined_data: MutableHandleObject,
) -> bool {
    if !unsafe { get_host_defined_global(cx, incumbent_global) } {
        return false;
    }
    host_defined_data.set(ptr::null_mut());
    true
}

unsafe extern "C" fn get_host_defined_global(
    _cx: *mut RawJSContext,
    out: MutableHandleObject,
) -> bool {
    // No incumbent global: a background script has no user interaction, and a
    // stored global could dangle after its realm is gone.
    out.set(ptr::null_mut());
    true
}

/// Runs every microtask that waits in the queue of this thread, until none is
/// left. It is the checkpoint of the browser: same thread, same context, only
/// between scripts.
unsafe extern "C" fn run_jobs(cx: *mut RawJSContext) {
    let Some(cx_ptr) = ptr::NonNull::new(cx) else {
        return;
    };
    // A promise reaction that queues another one runs it in this same loop; a
    // nested checkpoint would run it twice.
    if DRAINING.with(|flag| flag.replace(true)) {
        return;
    }
    unsafe {
        let mut context = mozjs::context::JSContext::from_ptr(cx_ptr);
        rooted!(&in(context) let mut generic_task = UndefinedValue());
        rooted!(&in(context) let mut task: *mut JSMicroTask = ptr::null_mut());
        rooted!(&in(context) let mut execution_global: *mut JSObject = ptr::null_mut());
        while HasAnyMicroTasks(context.raw_cx()) {
            JS_DequeueNextMicroTask(context.raw_cx(), generic_task.handle_mut().into());
            // Tell the engine when the queue is empty, so it can skip jobs it
            // would only create for an `await` of a settled promise.
            if !HasAnyMicroTasks(context.raw_cx()) {
                JobQueueIsEmpty(context.raw_cx());
            }
            let next = ToMaybeWrappedJSMicroTask(generic_task.as_ptr());
            if next.is_null() {
                continue;
            }
            task.set(next);
            execution_global.set(GetExecutionGlobalFromJSMicroTask(task.get()));
            if execution_global.get().is_null() {
                continue;
            }
            // The job runs in the realm it was made in, never in another one.
            let mut realm = mozjs::realm::AutoRealm::new_from_handle(
                &mut context,
                execution_global.handle(),
            );
            let realm_cx: &mut mozjs::context::JSContext = &mut realm;
            RunJSMicroTask(realm_cx.raw_cx(), task.handle().into());
        }
    }
    DRAINING.with(|flag| flag.set(false));
}

/// Never called: the browser enqueues no microtask that holds a JavaScript
/// value outside the garbage collector. The trap must exist all the same.
unsafe extern "C" fn trace_non_gc_thing_micro_task(_trc: *mut JSTracer, _value: *mut Value) {}

/// Runs every microtask and promise job that waits in the queue of this thread.
///
/// A job that throws reports through the engine's own error path; the context
/// stays usable, exactly as a page's microtask checkpoint does.
fn drain_jobs(context: &mut mozjs::context::JSContext) {
    // `RunJobs` may be called at any time the engine is not already running a
    // script, which is the case here: the script has returned.
    unsafe {
        mozjs::rust::wrappers2::RunJobs(context);
    }
}

/// Reads an array of UTF-16 code units as text.
///
/// The values are read one by one as numbers, so nothing of the string API of
/// SpiderMonkey is used.
unsafe fn read_units(
    context: &mut mozjs::context::JSContext,
    value: Handle<mozjs::jsval::JSVal>,
) -> String {
    unsafe {
        if !value.get().is_object() {
            return String::new();
        }
        let mut object = value.get().to_object();
        if object.is_null() {
            return String::new();
        }
        // The object is rooted for the whole read; the handle is only for the
        // calls below.
        let keep = mozjs::rust::RootedObjectVectorWrapper::new(context);
        keep.append(object);
        let handle = Handle::from_marked_location(&mut object);
        let mut length = 0u32;
        if !mozjs::rust::wrappers2::GetArrayLength(context, handle, &mut length) {
            return String::new();
        }
        // A sanity limit: 4 MB of text is far more than a message may carry.
        let length = length.min(2 * 1024 * 1024);
        let mut units: Vec<u16> = Vec::with_capacity(length.min(4096) as usize);
        for index in 0..length {
            rooted!(&in(context) let mut element = UndefinedValue());
            if !mozjs::rust::wrappers2::JS_GetElement(context, handle, index, element.handle_mut()) {
                break;
            }
            units.push(element.get().to_int32() as u16);
        }
        String::from_utf16_lossy(&units)
    }
}
