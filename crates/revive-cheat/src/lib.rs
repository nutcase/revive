use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Width {
    #[default]
    #[serde(rename = "8")]
    Byte,
    #[serde(rename = "16")]
    Half,
    #[serde(rename = "32")]
    Word,
}

impl Width {
    pub fn len_bytes(self) -> usize {
        match self {
            Self::Byte => 1,
            Self::Half => 2,
            Self::Word => 4,
        }
    }

    pub fn max_value(self) -> u32 {
        u32::MAX >> (32 - self.len_bytes() * 8)
    }

    pub fn fits(self, value: u32) -> bool {
        value <= self.max_value()
    }

    pub fn read(self, ram: &[u8], offset: usize) -> Option<u32> {
        let tail = ram.get(offset..)?;
        Some(match self {
            Self::Byte => u32::from(*tail.first()?),
            Self::Half => u32::from(u16::from_le_bytes(tail.get(..2)?.try_into().ok()?)),
            Self::Word => u32::from_le_bytes(tail.get(..4)?.try_into().ok()?),
        })
    }

    pub fn parse(self, input: &str) -> Option<u32> {
        let s = input.trim();
        let value = s.parse::<u32>().ok().or_else(|| parse_offset(s))?;
        self.fits(value).then_some(value)
    }

    fn is_byte(&self) -> bool {
        *self == Self::Byte
    }
}

#[derive(Clone)]
pub struct RamSnapshot {
    data: Vec<u8>,
}

impl RamSnapshot {
    pub fn capture(ram: &[u8]) -> Self {
        Self { data: ram.to_vec() }
    }

    pub fn get(&self, offset: u32) -> u8 {
        self.data.get(offset as usize).copied().unwrap_or(0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchFilter {
    Equal(u32),
    NotEqual(u32),
    GreaterThan(u32),
    LessThan(u32),
    Increased,
    Decreased,
    Changed,
    Unchanged,
    IncreasedBy(u32),
    DecreasedBy(u32),
}

impl SearchFilter {
    pub fn needs_snapshot(self) -> bool {
        matches!(
            self,
            Self::Increased
                | Self::Decreased
                | Self::Changed
                | Self::Unchanged
                | Self::IncreasedBy(_)
                | Self::DecreasedBy(_)
        )
    }
}

pub struct CheatSearch {
    snapshot: Option<RamSnapshot>,
    // Before the first filter all aligned offsets are implicit.
    candidates: Option<Vec<u32>>,
    ram_size: usize,
    width: Width,
}

impl CheatSearch {
    pub fn new(ram_size: usize) -> Self {
        Self {
            snapshot: None,
            candidates: None,
            ram_size,
            width: Width::Byte,
        }
    }

    pub fn resize(&mut self, ram_size: usize) {
        if self.ram_size != ram_size {
            self.ram_size = ram_size;
            self.reset();
        }
    }

    pub fn set_width(&mut self, width: Width) {
        if self.width != width {
            self.width = width;
            self.reset();
        }
    }

    pub fn snapshot(&mut self, ram: &[u8]) {
        self.resize(ram.len());
        if let Some(snapshot) = &mut self.snapshot {
            snapshot.data.copy_from_slice(ram);
        } else {
            self.snapshot = Some(RamSnapshot::capture(ram));
        }
    }

    pub fn has_snapshot(&self) -> bool {
        self.snapshot.is_some()
    }

    pub fn previous_value(&self, offset: u32) -> Option<u32> {
        self.width
            .read(&self.snapshot.as_ref()?.data, offset as usize)
    }

    pub fn apply_filter(&mut self, filter: SearchFilter, ram: &[u8]) {
        self.resize(ram.len());
        if filter.needs_snapshot() && !self.has_snapshot() {
            return;
        }
        let width = self.width;
        let snapshot = self.snapshot.as_ref();
        let matches = |&addr: &u32| {
            let offset = addr as usize;
            let current = width.read(ram, offset).unwrap();
            let previous = || width.read(&snapshot.unwrap().data, offset).unwrap();
            match filter {
                SearchFilter::Equal(v) => current == v,
                SearchFilter::NotEqual(v) => current != v,
                SearchFilter::GreaterThan(v) => current > v,
                SearchFilter::LessThan(v) => current < v,
                SearchFilter::Increased => current > previous(),
                SearchFilter::Decreased => current < previous(),
                SearchFilter::Changed => current != previous(),
                SearchFilter::Unchanged => current == previous(),
                SearchFilter::IncreasedBy(v) => {
                    current == (previous().wrapping_add(v) & width.max_value())
                }
                SearchFilter::DecreasedBy(v) => {
                    current == (previous().wrapping_sub(v) & width.max_value())
                }
            }
        };
        if let Some(addrs) = &mut self.candidates {
            addrs.retain(matches);
        } else {
            self.candidates = Some(
                (0..self.candidate_count() as u32)
                    .map(|i| i * width.len_bytes() as u32)
                    .filter(matches)
                    .collect(),
            );
        }
        self.snapshot(ram);
    }

    pub fn reset(&mut self) {
        self.snapshot = None;
        self.candidates = None;
    }

    pub fn candidate(&self, index: usize) -> Option<u32> {
        match &self.candidates {
            Some(items) => items.get(index).copied(),
            None if index < self.candidate_count() => Some((index * self.width.len_bytes()) as u32),
            None => None,
        }
    }

    pub fn candidate_count(&self) -> usize {
        self.candidates
            .as_ref()
            .map_or(self.ram_size / self.width.len_bytes(), Vec::len)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CheatEntry {
    pub region: String,
    pub offset: u32,
    #[serde(default, skip_serializing_if = "Width::is_byte")]
    pub width: Width,
    pub value: u32,
    pub enabled: bool,
    pub label: String,
}

pub struct CheatManager {
    pub entries: Vec<CheatEntry>,
}

impl Default for CheatManager {
    fn default() -> Self {
        Self::new()
    }
}

impl CheatManager {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    pub fn add(&mut self, region: impl Into<String>, offset: u32, value: u8, label: String) {
        self.add_value(region, offset, Width::Byte, u32::from(value), label);
    }

    pub fn add_value(
        &mut self,
        region: impl Into<String>,
        offset: u32,
        width: Width,
        value: u32,
        label: String,
    ) {
        self.entries.push(CheatEntry {
            width,
            region: region.into(),
            offset,
            value,
            enabled: true,
            label,
        });
    }

    pub fn remove(&mut self, index: usize) {
        if index < self.entries.len() {
            self.entries.remove(index);
        }
    }

    pub fn save_to_file(&self, path: &std::path::Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
        }
        let json = serde_json::to_string_pretty(&self.entries).map_err(|err| err.to_string())?;
        std::fs::write(path, json).map_err(|err| err.to_string())
    }

    pub fn load_from_file(path: &std::path::Path) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|err| err.to_string())?;
        let entries: Vec<CheatEntry> =
            serde_json::from_slice(&bytes).map_err(|err| err.to_string())?;
        if entries.iter().any(|entry| !entry.width.fits(entry.value)) {
            return Err("Cheat value exceeds its width".into());
        }
        Ok(Self { entries })
    }

    pub fn enabled_entries(&self) -> impl Iterator<Item = &CheatEntry> {
        self.entries.iter().filter(|entry| entry.enabled)
    }
}

pub fn parse_u8_value(input: &str) -> Option<u8> {
    let s = input.trim();
    s.parse::<u8>().ok().or_else(|| {
        let hex = s
            .trim_start_matches('$')
            .trim_start_matches("0x")
            .trim_start_matches("0X");
        u8::from_str_radix(hex, 16).ok()
    })
}

pub fn parse_offset(input: &str) -> Option<u32> {
    let s = input
        .trim()
        .trim_start_matches('$')
        .trim_start_matches("0x")
        .trim_start_matches("0X");
    u32::from_str_radix(s, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_equal_filters_candidates() {
        let mut ram = vec![0; 256];
        ram[0x10] = 0x42;
        ram[0x20] = 0x42;
        ram[0x30] = 0x99;

        let mut search = CheatSearch::new(ram.len());
        search.apply_filter(SearchFilter::Equal(0x42), &ram);

        assert_eq!(search.candidate_count(), 2);
        assert_eq!(search.candidate(0), Some(0x10));
        assert_eq!(search.candidate(1), Some(0x20));
    }

    #[test]
    fn aligned_search_resets_on_width_change_and_filters_across_wrap() {
        let mut search = CheatSearch::new(9);
        search.set_width(Width::Half);
        assert_eq!(search.candidate_count(), 4);
        assert_eq!(search.candidate(3), Some(6));
        let mut ram = [0, 0, 0xff, 0xff, 0xff, 0xff, 0x34, 0x12, 0xab];
        search.apply_filter(SearchFilter::Equal(65535), &ram);
        assert_eq!(search.candidate_count(), 2);
        ram[2..4].fill(0);
        search.apply_filter(SearchFilter::IncreasedBy(1), &ram);
        assert_eq!(search.candidate(0), Some(2));
        assert_eq!(search.candidate_count(), 1);
        search.set_width(Width::Word);
        assert!(!search.has_snapshot());
        assert_eq!(search.candidate_count(), 2);
        search.apply_filter(SearchFilter::Equal(0x1234ffff), &ram);
        assert_eq!(search.candidate(0), Some(4));
        ram[7] = 0;
        search.apply_filter(SearchFilter::DecreasedBy(0x12000000), &ram);
        assert_eq!(search.candidate_count(), 1);
        assert_eq!(Width::Word.read(&ram, 6), None);
        assert_eq!(Width::Half.parse("65536"), None);
        assert_eq!(Width::Word.parse("0xFFFFFFFF"), Some(u32::MAX));
        assert_eq!(Width::Half.parse("500"), Some(500));
    }

    #[test]
    fn manager_roundtrips_json() {
        let path = std::env::temp_dir().join(format!("revive-cheats-{}.json", std::process::id()));
        let mut manager = CheatManager::new();
        manager.add("wram", 0x1234, 0x56, "test".to_string());

        manager.add_value("ram", 8, Width::Word, u32::MAX, "wide".into());
        manager.save_to_file(&path).unwrap();
        let data: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(data[0].get("width").is_none());
        let loaded = CheatManager::load_from_file(&path).unwrap();
        let _ = std::fs::remove_file(path);

        assert_eq!(loaded.entries.len(), 2);
        assert_eq!(loaded.entries[1].width, Width::Word);
        assert_eq!(loaded.entries[1].value, u32::MAX);
        assert_eq!(loaded.entries[0].width, Width::Byte);
        assert_eq!(loaded.entries[0].region, "wram");
        assert_eq!(loaded.entries[0].offset, 0x1234);
        assert_eq!(loaded.entries[0].value, 0x56);
    }
}
