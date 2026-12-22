//! The machine's load, for the verifier that only runs when the machine is quiet.

/// The one-minute load average, or `None` when the system does not say.
pub fn load_average() -> Option<f64> {
    let mut avg = [0f64; 1];
    // SAFETY: `getloadavg` writes at most `nelem` doubles into the buffer, which holds exactly one.
    let n = unsafe { libc::getloadavg(avg.as_mut_ptr(), 1) };
    (n >= 1).then_some(avg[0])
}

/// The one- and five-minute load averages, or `None` when the system does not say. A machine is only
/// quiet when both are low: the one-minute figure alone drops in a lull between two heavy runs.
pub fn load_averages() -> Option<(f64, f64)> {
    let mut avg = [0f64; 2];
    // SAFETY: `getloadavg` writes at most `nelem` doubles into the buffer, which holds exactly two.
    let n = unsafe { libc::getloadavg(avg.as_mut_ptr(), 2) };
    (n >= 2).then_some((avg[0], avg[1]))
}

/// Makes the calling thread yield to the rest of the machine (background work).
pub fn lower_thread_priority() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn pthread_set_qos_class_self_np(class: u32, relative: i32) -> i32;
        }
        /// `QOS_CLASS_UTILITY`.
        const UTILITY: u32 = 0x11;
        // SAFETY: changes only the calling thread's class; a failure leaves it as it was.
        let _ = unsafe { pthread_set_qos_class_self_np(UTILITY, 0) };
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: on Linux the niceness of `who = 0` is the calling thread's; it takes no pointers.
        let _ = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10) };
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_load_is_a_small_non_negative_number() {
        let l = super::load_average().expect("macOS answers");
        assert!((0.0..10_000.0).contains(&l));
        let (one, five) = super::load_averages().expect("macOS answers");
        assert!((0.0..10_000.0).contains(&one) && (0.0..10_000.0).contains(&five));
    }
}
