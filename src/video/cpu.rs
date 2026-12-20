use crate::i18n::Language;
use crate::video::WorkerSlot;

#[derive(Clone)]
pub struct CpuTopology {
    pub p_core_masks: Vec<usize>,
    pub e_core_masks: Vec<usize>,
    pub logical_processors: usize,
    pub detected: bool,
    pub fallback_logical_processors: usize,
    pub fallback_worker_limit: usize,
}

impl CpuTopology {
    pub fn detect() -> Self {
        #[cfg(target_os = "windows")]
        {
            if let Some(raw_cores) = win_cpu::processor_core_masks() {
                if !raw_cores.is_empty() {
                    let max_smt = raw_cores
                        .iter()
                        .map(|(_, mask)| mask.count_ones())
                        .max()
                        .unwrap_or(1);

                    let min_smt = raw_cores
                        .iter()
                        .map(|(_, mask)| mask.count_ones())
                        .min()
                        .unwrap_or(1);

                    let max_efficiency = raw_cores
                        .iter()
                        .map(|(efficiency, _)| *efficiency)
                        .max()
                        .unwrap_or(0);

                    let min_efficiency = raw_cores
                        .iter()
                        .map(|(efficiency, _)| *efficiency)
                        .min()
                        .unwrap_or(0);

                    let is_hybrid = (max_efficiency != min_efficiency) || (max_smt != min_smt);

                    let mut p_core_masks = Vec::new();
                    let mut e_core_masks = Vec::new();

                    if is_hybrid {
                        for (efficiency, mask) in &raw_cores {
                            if *efficiency == max_efficiency {
                                p_core_masks.push(*mask);
                            } else {
                                e_core_masks.push(*mask);
                            }
                        }
                    } else {
                        for (_, mask) in &raw_cores {
                            p_core_masks.push(*mask);
                        }
                    }

                    let logical_processors = raw_cores
                        .iter()
                        .map(|(_, mask)| mask.count_ones() as usize)
                        .sum();

                    return Self {
                        p_core_masks,
                        e_core_masks,
                        logical_processors,
                        detected: true,
                        fallback_logical_processors: 0,
                        fallback_worker_limit: 0,
                    };
                }
            }
        }

        let fallback_logical = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);

        Self {
            p_core_masks: Vec::new(),
            e_core_masks: Vec::new(),
            logical_processors: 0,
            detected: false,
            fallback_logical_processors: fallback_logical,
            fallback_worker_limit: fallback_logical,
        }
    }

    pub fn is_hybrid(&self) -> bool {
        self.detected && !self.e_core_masks.is_empty()
    }

    pub fn physical_core_count(&self) -> usize {
        if self.detected {
            self.p_core_masks.len() + self.e_core_masks.len()
        } else {
            let fallback = self.fallback_logical_processors;
            (fallback / 2).max(1)
        }
    }

    /// По умолчанию задействуем все логические потоки (включая SMT/Hyper-Threading).
    pub fn recommended_workers(&self) -> usize {
        self.max_workers_for_mode(crate::video::CoreMode::Auto)
    }

    /// Максимум воркеров = число ЛОГИЧЕСКИХ потоков выбранных ядер.
    /// Раньше считались физические ядра, из-за чего второй HT-поток каждого P-ядра простаивал.
    pub fn max_workers_for_mode(&self, core_mode: crate::video::CoreMode) -> usize {
        use crate::video::CoreMode;

        if !self.detected {
            return self.fallback_worker_limit.max(1);
        }

        let p_threads = logical_thread_count(&self.p_core_masks);
        let e_threads = logical_thread_count(&self.e_core_masks);

        match core_mode {
            CoreMode::POnly => p_threads.max(1),
            CoreMode::EOnly => e_threads.max(1),
            CoreMode::Auto => (p_threads + e_threads).max(1),
        }
    }

    pub fn description(&self, lang: Language) -> String {
        self.format_info(lang)
    }

    /// Распределяет воркеров по ЛОГИЧЕСКИМ потокам.
    ///
    /// Порядок заполнения (для Auto на гибридных CPU):
    ///   1. по одному потоку на каждое P-ядро;
    ///   2. по одному потоку на каждое E-ядро;
    ///   3. вторые (SMT/HT) потоки P-ядер.
    /// Так при небольшом числе воркеров каждый получает целое ядро, а при максимуме
    /// заняты все логические процессоры (на i5-14600K: 6 + 8 + 6 = 20).
    ///
    /// Маска слота — маска всего физического ядра: два воркера одного P-ядра
    /// ограничены его HT-парой, а планировщик Windows сам раскладывает их по
    /// двум логическим процессорам (и может перекинуть поток, если сосед занят).
    pub fn pick_worker_slots(&self, max_workers: usize, core_mode: crate::video::CoreMode) -> Vec<WorkerSlot> {
        use crate::video::CoreMode;

        let max_workers = max_workers.max(1);

        if !self.detected {
            let count = max_workers.min(self.fallback_worker_limit).max(1);
            return vec![WorkerSlot::default(); count];
        }

        let p_slots = smt_ordered_slots(&self.p_core_masks, true);
        let e_slots = smt_ordered_slots(&self.e_core_masks, false);

        let ordered: Vec<WorkerSlot> = match core_mode {
            CoreMode::POnly => p_slots.primary.into_iter().chain(p_slots.siblings).collect(),
            CoreMode::EOnly => e_slots.primary.into_iter().chain(e_slots.siblings).collect(),
            CoreMode::Auto => p_slots
                .primary
                .into_iter()
                .chain(e_slots.primary)
                .chain(p_slots.siblings)
                .chain(e_slots.siblings)
                .collect(),
        };

        if ordered.is_empty() {
            return vec![WorkerSlot::default(); max_workers.min(4)];
        }

        ordered.into_iter().take(max_workers).collect()
    }

    pub fn format_info(&self, lang: Language) -> String {
        if self.detected {
            if self.is_hybrid() {
                match lang {
                    Language::Ru => format!(
                        "Обнаружено {} P + {} E ядер ({} логических потоков)",
                        self.p_core_masks.len(),
                        self.e_core_masks.len(),
                        self.logical_processors
                    ),
                    Language::En => format!(
                        "Detected {} P + {} E cores ({} logical threads)",
                        self.p_core_masks.len(),
                        self.e_core_masks.len(),
                        self.logical_processors
                    ),
                }
            } else {
                match lang {
                    Language::Ru => format!(
                        "Обнаружено {} физических ядер ({} логических потоков)",
                        self.physical_core_count(),
                        self.logical_processors
                    ),
                    Language::En => format!(
                        "Detected {} physical cores ({} logical threads)",
                        self.physical_core_count(),
                        self.logical_processors
                    ),
                }
            }
        } else {
            match lang {
                Language::Ru => format!(
                    "Обнаружено {} физических ядер ({} логических потоков)",
                    self.physical_core_count(),
                    self.fallback_logical_processors
                ),
                Language::En => format!(
                    "Detected {} physical cores ({} logical threads)",
                    self.physical_core_count(),
                    self.fallback_logical_processors
                ),
            }
        }
    }
}

/// Суммарное число логических процессоров во всех масках ядер.
fn logical_thread_count(core_masks: &[usize]) -> usize {
    core_masks.iter().map(|mask| mask.count_ones() as usize).sum()
}

/// Слоты одного типа ядер, разбитые на «первые» потоки ядер и SMT-соседей.
struct SmtSlots {
    /// По одному слоту на физическое ядро.
    primary: Vec<WorkerSlot>,
    /// Дополнительные слоты для 2-го (3-го, ...) логического потока ядра.
    siblings: Vec<WorkerSlot>,
}

/// Строит слоты: каждое ядро даёт столько слотов, сколько у него логических потоков.
/// Порядок соседей чередуется по ядрам (core0, core1, ..., затем 3-й поток core0, ...),
/// чтобы при частичной загрузке нагрузка распределялась равномерно.
fn smt_ordered_slots(core_masks: &[usize], is_p_core: bool) -> SmtSlots {
    let primary = core_masks
        .iter()
        .map(|&mask| WorkerSlot {
            affinity_mask: mask,
            is_p_core,
        })
        .collect();

    let max_smt = core_masks
        .iter()
        .map(|mask| mask.count_ones() as usize)
        .max()
        .unwrap_or(0);

    let mut siblings = Vec::new();
    for smt_level in 1..max_smt {
        for &mask in core_masks {
            if (mask.count_ones() as usize) > smt_level {
                siblings.push(WorkerSlot {
                    affinity_mask: mask,
                    is_p_core,
                });
            }
        }
    }

    SmtSlots { primary, siblings }
}

#[cfg(target_os = "windows")]
pub mod win_cpu {
    use std::ffi::{c_void, OsStr};
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLogicalProcessorInformationEx(
            relationship_type: u32,
            buffer: *mut c_void,
            returned_length: *mut u32,
        ) -> i32;

        fn GetCurrentThread() -> *mut c_void;
        fn SetThreadAffinityMask(h_thread: *mut c_void, dw_thread_affinity_mask: usize) -> usize;

        fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> *mut c_void;
        fn GlobalLock(h_mem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(h_mem: *mut c_void) -> i32;
        fn GlobalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(h_wnd_new_owner: *mut c_void) -> i32;
        fn EmptyClipboard() -> i32;
        fn CloseClipboard() -> i32;
        fn SetClipboardData(u_format: u32, h_mem: *mut c_void) -> *mut c_void;
    }

    pub struct ThreadAffinityGuard {
        previous_mask: usize,
    }

    impl ThreadAffinityGuard {
        pub fn pin(mask: usize) -> Self {
            if mask == 0 {
                return Self { previous_mask: 0 };
            }

            let previous_mask = unsafe { SetThreadAffinityMask(GetCurrentThread(), mask) };
            Self { previous_mask }
        }
    }

    impl Drop for ThreadAffinityGuard {
        fn drop(&mut self) {
            if self.previous_mask != 0 {
                unsafe {
                    let _ = SetThreadAffinityMask(GetCurrentThread(), self.previous_mask);
                }
            }
        }
    }

    pub fn set_clipboard_text(text: &str) {
        const CF_UNICODETEXT: u32 = 13;
        const GMEM_MOVEABLE: u32 = 0x0002;

        let wide: Vec<u16> = OsStr::new(text)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let byte_len = wide.len() * size_of::<u16>();

        unsafe {
            if OpenClipboard(std::ptr::null_mut()) != 0 {
                EmptyClipboard();
                let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
                if !hmem.is_null() {
                    let locked = GlobalLock(hmem) as *mut u16;
                    if !locked.is_null() {
                        std::ptr::copy_nonoverlapping(wide.as_ptr(), locked, wide.len());
                        GlobalUnlock(hmem);
                        if SetClipboardData(CF_UNICODETEXT, hmem).is_null() {
                            GlobalFree(hmem);
                        }
                    } else {
                        GlobalFree(hmem);
                    }
                }
                CloseClipboard();
            }
        }
    }

    pub fn processor_core_masks() -> Option<Vec<(u8, usize)>> {
        const RELATION_PROCESSOR_CORE: u32 = 0;

        let mut required_length = 0u32;

        unsafe {
            let _ = GetLogicalProcessorInformationEx(
                RELATION_PROCESSOR_CORE,
                std::ptr::null_mut(),
                &mut required_length,
            );
        }

        if required_length == 0 {
            return None;
        }

        let mut buffer = vec![0u8; required_length as usize];
        let mut returned_length = required_length;

        let success = unsafe {
            GetLogicalProcessorInformationEx(
                RELATION_PROCESSOR_CORE,
                buffer.as_mut_ptr().cast::<c_void>(),
                &mut returned_length,
            )
        };

        if success == 0 {
            return None;
        }

        let valid_length = (returned_length as usize).min(buffer.len());
        buffer.truncate(valid_length);

        let pointer_size = size_of::<usize>();
        let group_affinity_size = pointer_size + 8;

        let mut result = Vec::new();
        let mut offset = 0usize;

        while offset.saturating_add(8) <= buffer.len() {
            let header = buffer.get(offset..offset + 8)?;
            let relationship_type = u32::from_ne_bytes(header[0..4].try_into().ok()?);
            let record_size = u32::from_ne_bytes(header[4..8].try_into().ok()?) as usize;

            if record_size < 8 {
                break;
            }

            let record_end = offset.checked_add(record_size)?;
            if record_end > buffer.len() {
                break;
            }

            if relationship_type == RELATION_PROCESSOR_CORE {
                let body_offset = offset + 8;

                if record_size >= 8 + 24 {
                    let efficiency_class = *buffer.get(body_offset + 1)?;

                    let group_count_bytes = buffer.get(body_offset + 22..body_offset + 24)?;
                    let group_count =
                        u16::from_ne_bytes(group_count_bytes.try_into().ok()?) as usize;

                    let group_mask_offset = body_offset + 24;
                    let mut core_mask = 0usize;

                    for group_index in 0..group_count {
                        let item_offset = group_mask_offset
                            .checked_add(group_index.checked_mul(group_affinity_size)?)?;
                        let item_end = item_offset.checked_add(group_affinity_size)?;

                        if item_end > record_end {
                            break;
                        }

                        let mask_bytes = buffer.get(item_offset..item_offset + pointer_size)?;
                        let mask = usize::from_ne_bytes(mask_bytes.try_into().ok()?);

                        let group_offset = item_offset + pointer_size;
                        let group_bytes = buffer.get(group_offset..group_offset + 2)?;
                        let group = u16::from_ne_bytes(group_bytes.try_into().ok()?);

                        if group == 0 {
                            core_mask |= mask;
                        }
                    }

                    if core_mask != 0 {
                        result.push((efficiency_class, core_mask));
                    }
                }
            }

            offset = record_end;
        }

        if result.is_empty() {
            None
        } else {
            Some(result)
        }
    }
}

#[cfg(target_os = "windows")]
pub fn pin_current_thread(mask: usize) -> win_cpu::ThreadAffinityGuard {
    win_cpu::ThreadAffinityGuard::pin(mask)
}

#[cfg(not(target_os = "windows"))]
pub struct DummyAffinityGuard;

#[cfg(not(target_os = "windows"))]
pub fn pin_current_thread(_mask: usize) -> DummyAffinityGuard {
    DummyAffinityGuard
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video::CoreMode;

    /// i5-14600K: 6 P-ядер с HT (логические 0..11) + 8 E-ядер (12..19).
    fn raptor_lake_14600k() -> CpuTopology {
        CpuTopology {
            p_core_masks: (0..6).map(|i| 0b11usize << (i * 2)).collect(),
            e_core_masks: (12..20).map(|i| 1usize << i).collect(),
            logical_processors: 20,
            detected: true,
            fallback_logical_processors: 0,
            fallback_worker_limit: 0,
        }
    }

    #[test]
    fn uses_all_logical_threads_on_hybrid_cpu() {
        let topo = raptor_lake_14600k();
        assert_eq!(topo.max_workers_for_mode(CoreMode::Auto), 20);
        assert_eq!(topo.max_workers_for_mode(CoreMode::POnly), 12);
        assert_eq!(topo.max_workers_for_mode(CoreMode::EOnly), 8);
        assert_eq!(topo.recommended_workers(), 20);

        let slots = topo.pick_worker_slots(20, CoreMode::Auto);
        assert_eq!(slots.len(), 20);
        assert_eq!(slots.iter().filter(|s| s.is_p_core).count(), 12);
        // Каждое P-ядро получает ровно два воркера (оба HT-потока).
        for i in 0..6 {
            let mask = 0b11usize << (i * 2);
            assert_eq!(slots.iter().filter(|s| s.affinity_mask == mask).count(), 2);
        }
    }

    #[test]
    fn fills_whole_cores_before_smt_siblings() {
        let topo = raptor_lake_14600k();
        // 14 воркеров = 6 P + 8 E, по одному на физическое ядро.
        let slots = topo.pick_worker_slots(14, CoreMode::Auto);
        let mut masks: Vec<usize> = slots.iter().map(|s| s.affinity_mask).collect();
        masks.sort_unstable();
        masks.dedup();
        assert_eq!(masks.len(), 14);

        // 8 воркеров в POnly = 6 ядер + 2 HT-соседа.
        assert_eq!(topo.pick_worker_slots(8, CoreMode::POnly).len(), 8);
        assert_eq!(topo.pick_worker_slots(99, CoreMode::POnly).len(), 12);
    }
}
