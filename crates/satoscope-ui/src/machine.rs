//! Whether the machine is below the least that is asked of it for the window
//! to be quick. It is told in one line and nothing is refused: all sizes
//! follow what is entered and measured.

use std::path::Path;

/// The least memory to enter, in GB.
const LEAST_GB: u64 = 16;

/// The line that says where the machine is below it: by the memory entered,
/// the kind of graphics card and, where it can be told, whether the index is
/// on a disk that turns.
pub(crate) fn warning(
    memory_gb: u64,
    card: wgpu::DeviceType,
    turns: Option<bool>,
) -> Option<String> {
    let mut below = Vec::new();
    if memory_gb < LEAST_GB {
        below.push(format!("{memory_gb} GB of memory entered, not {LEAST_GB}"));
    }
    match card {
        wgpu::DeviceType::IntegratedGpu => below.push("an integrated graphics card".to_owned()),
        wgpu::DeviceType::Cpu => below.push("no graphics card, only software".to_owned()),
        _ => {}
    }
    if turns == Some(true) {
        below.push("the index is not on an SSD".to_owned());
    }

    (!below.is_empty()).then(|| format!("Below the minimum, it may be slow: {}", below.join("; ")))
}

/// Whether the disk that holds `folder` turns, where the system tells.
#[cfg(target_os = "linux")]
pub(crate) fn turns(folder: &Path) -> Option<bool> {
    use std::os::unix::fs::MetadataExt;

    let device = std::fs::metadata(folder).ok()?.dev();
    let major = ((device >> 8) & 0xfff) | ((device >> 32) & !0xfff);
    let minor = (device & 0xff) | ((device >> 12) & !0xff);
    let block = format!("/sys/dev/block/{major}:{minor}");
    // A partition has it on the disk above it.
    let told = ["queue/rotational", "../queue/rotational"]
        .iter()
        .find_map(|file| std::fs::read_to_string(format!("{block}/{file}")).ok())?;

    Some(told.trim() == "1")
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn turns(_folder: &Path) -> Option<bool> {
    None
}

#[cfg(test)]
mod tests {
    use wgpu::DeviceType;

    use super::*;

    #[test]
    fn only_what_is_below_is_told() {
        assert_eq!(warning(16, DeviceType::DiscreteGpu, Some(false)), None);
        assert_eq!(warning(64, DeviceType::Other, None), None);
        assert_eq!(
            warning(8, DeviceType::IntegratedGpu, Some(true)).unwrap(),
            "Below the minimum, it may be slow: 8 GB of memory entered, not 16; \
             an integrated graphics card; the index is not on an SSD"
        );
        assert!(
            warning(16, DeviceType::Cpu, None)
                .unwrap()
                .ends_with("only software")
        );
    }
}
