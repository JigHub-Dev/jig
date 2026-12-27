//! Windows keeps no load average (see `../load.rs`): the verifier cannot wait for a quiet machine.

pub fn load_average() -> Option<f64> {
    None
}

pub fn load_averages() -> Option<(f64, f64)> {
    None
}

pub fn lower_thread_priority() {
    use windows_sys::Win32::System::Threading as th;
    // SAFETY: changes only the calling thread; a failure leaves it as it was.
    unsafe {
        th::SetThreadPriority(th::GetCurrentThread(), th::THREAD_PRIORITY_BELOW_NORMAL);
    }
}
