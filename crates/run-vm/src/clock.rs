//! Whether this host's time-stamp counter, from which the monitor makes the guest's, is the same on all its CPUs.
use crate::Error;

/// What the kernel tells the time by at the moment.
const SOURCE: &str = "/sys/devices/system/clocksource/clocksource0/current_clocksource";

/// Whether the kernel keeps time by something else, as it does once it has found the counters apart: then a line for the log that says so. It refuses a
/// host whose kernel has neither. Where the file is missing, or the host is a virtual machine and has a clock of its hypervisor's there, KVM's own answer
/// has to do.
pub(crate) fn apart() -> Result<Option<String>, Error> {
    std::fs::read_to_string(SOURCE).map_or(Ok(None), |source| judge(source.trim()))
}

fn judge(source: &str) -> Result<Option<String>, Error> {
    match source {
        "tsc" | "kvm-clock" => Ok(None),
        _ if source.starts_with("hyperv_clocksource") => Ok(None),
        "hpet" | "acpi_pm" => Ok(Some(format!(
            "run-vm: this PC's Linux keeps time by `{source}`, not by the CPUs' time-stamp counters. The guest's time is right all the same, but each time that \
             KVM asks for it takes longer. The lines with `tsc` in `sudo dmesg` say why, and an update of the PC's BIOS may cure it\n"
        ))),
        _ => Err(refusal(&format!(
            "this PC's Linux keeps time by `{source}` and not by the CPU's time-stamp counter"
        ))),
    }
}

/// What is wrong, and what the user can look at.
pub(crate) fn refusal(found: &str) -> Error {
    Error::new(format!(
        "{found}, so time could run backwards in the guest, and macOS stops when it does: \
         the lines with `tsc` in `sudo dmesg` say why, and an update of the PC's BIOS may cure it"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_that_has_given_up_its_counter_runs_by_another_steady_clock_alone() {
        for good in ["tsc", "kvm-clock", "hyperv_clocksource_tsc_page"] {
            assert!(judge(good).unwrap().is_none(), "{good}");
        }
        for other in ["hpet", "acpi_pm"] {
            let line = judge(other).unwrap().expect(other);
            assert!(line.contains(&format!("`{other}`")), "{line}");
        }
        for other in ["jiffies", "tsc-early", ""] {
            let refusal = judge(other).expect_err(other).to_string();
            assert!(refusal.contains(&format!("`{other}`")), "{refusal}");
        }
    }
}
