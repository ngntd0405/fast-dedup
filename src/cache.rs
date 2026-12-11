use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAGIC: &[u8; 16] = b"FDUP_CACHE_V1\0\0\0";

#[derive(Clone, Debug)]
pub struct CachedMediaSig {
    pub media_kind: u8, // 0 = Image, 1 = Video
    pub width: u32,
    pub height: u32,
    pub phash: u64,
    pub quad_rgb: [u8; 12],
    pub duration_ms: u64,
}

#[derive(Clone, Debug)]
pub struct CacheEntry {
    pub size: u64,
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
    pub partial_hash: Option<([u8; 32], bool)>,
    pub full_hash: Option<[u8; 32]>,
    pub media_sig: Option<CachedMediaSig>,
}

pub struct HashCache {
    path: PathBuf,
    entries: HashMap<String, CacheEntry>,
    dirty: bool,
    enabled: bool,
}

impl HashCache {
    pub fn load(path: PathBuf, enabled: bool, clear: bool) -> Self {
        if !enabled {
            return Self {
                path,
                entries: HashMap::new(),
                dirty: false,
                enabled: false,
            };
        }

        if clear {
            let _ = fs::remove_file(&path);
            return Self {
                path,
                entries: HashMap::new(),
                dirty: false,
                enabled: true,
            };
        }

        let entries = read_cache_file(&path).unwrap_or_default();
        Self {
            path,
            entries,
            dirty: false,
            enabled: true,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn get_matching(
        &self,
        key: &str,
        size: u64,
        mtime: Option<(i64, u32)>,
    ) -> Option<&CacheEntry> {
        if !self.enabled {
            return None;
        }
        let (secs, nanos) = mtime?;
        let entry = self.entries.get(key)?;
        if entry.size == size && entry.mtime_secs == secs && entry.mtime_nanos == nanos {
            Some(entry)
        } else {
            None
        }
    }

    pub fn upsert_partial(
        &mut self,
        key: String,
        size: u64,
        mtime: Option<(i64, u32)>,
        hash: [u8; 32],
        is_full: bool,
    ) {
        if !self.enabled {
            return;
        }
        let Some((secs, nanos)) = mtime else {
            return;
        };
        let entry = self.entry_for_update(key, size, secs, nanos);
        entry.partial_hash = Some((hash, is_full));
        if is_full {
            entry.full_hash = Some(hash);
        }
        self.dirty = true;
    }

    pub fn upsert_full(
        &mut self,
        key: String,
        size: u64,
        mtime: Option<(i64, u32)>,
        hash: [u8; 32],
    ) {
        if !self.enabled {
            return;
        }
        let Some((secs, nanos)) = mtime else {
            return;
        };
        let entry = self.entry_for_update(key, size, secs, nanos);
        entry.full_hash = Some(hash);
        self.dirty = true;
    }

    pub fn upsert_media(
        &mut self,
        key: String,
        size: u64,
        mtime: Option<(i64, u32)>,
        sig: CachedMediaSig,
    ) {
        if !self.enabled {
            return;
        }
        let Some((secs, nanos)) = mtime else {
            return;
        };
        let entry = self.entry_for_update(key, size, secs, nanos);
        entry.media_sig = Some(sig);
        self.dirty = true;
    }

    fn entry_for_update(
        &mut self,
        key: String,
        size: u64,
        secs: i64,
        nanos: u32,
    ) -> &mut CacheEntry {
        let needs_reset = self
            .entries
            .get(&key)
            .map(|e| e.size != size || e.mtime_secs != secs || e.mtime_nanos != nanos)
            .unwrap_or(true);

        if needs_reset {
            self.entries.insert(
                key.clone(),
                CacheEntry {
                    size,
                    mtime_secs: secs,
                    mtime_nanos: nanos,
                    partial_hash: None,
                    full_hash: None,
                    media_sig: None,
                },
            );
        }
        self.entries.get_mut(&key).unwrap()
    }

    pub fn save(&mut self) -> io::Result<()> {
        if !self.enabled || !self.dirty {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }

        let tmp_path = self.path.with_extension("bin.tmp");
        {
            let file = File::create(&tmp_path)?;
            let mut w = BufWriter::new(file);
            w.write_all(MAGIC)?;
            w.write_all(&(self.entries.len() as u64).to_le_bytes())?;

            for (key, e) in &self.entries {
                let kb = key.as_bytes();
                if kb.len() > 32768 {
                    continue;
                }
                w.write_all(&(kb.len() as u32).to_le_bytes())?;
                w.write_all(kb)?;
                w.write_all(&e.size.to_le_bytes())?;
                w.write_all(&e.mtime_secs.to_le_bytes())?;
                w.write_all(&e.mtime_nanos.to_le_bytes())?;

                let mut flags: u8 = 0;
                if e.partial_hash.is_some() {
                    flags |= 0x01;
                }
                if e.full_hash.is_some() {
                    flags |= 0x02;
                }
                if e.media_sig.is_some() {
                    flags |= 0x04;
                }
                w.write_all(&[flags])?;

                if let Some((ph, is_full)) = e.partial_hash {
                    w.write_all(&ph)?;
                    w.write_all(&[u8::from(is_full)])?;
                }
                if let Some(fh) = e.full_hash {
                    w.write_all(&fh)?;
                }
                if let Some(ref ms) = e.media_sig {
                    w.write_all(&[ms.media_kind])?;
                    w.write_all(&ms.width.to_le_bytes())?;
                    w.write_all(&ms.height.to_le_bytes())?;
                    w.write_all(&ms.phash.to_le_bytes())?;
                    w.write_all(&ms.quad_rgb)?;
                    w.write_all(&ms.duration_ms.to_le_bytes())?;
                }
            }
            w.flush()?;
        }

        // Ghi đè an toàn (atomic replace)
        if fs::rename(&tmp_path, &self.path).is_err() {
            let _ = fs::remove_file(&self.path);
            fs::rename(&tmp_path, &self.path)?;
        }

        self.dirty = false;
        Ok(())
    }
}

pub fn default_cache_path() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(base) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(base).join("fast-dedup").join("cache.bin");
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
            return PathBuf::from(xdg).join("fast-dedup").join("cache.bin");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".cache")
                .join("fast-dedup")
                .join("cache.bin");
        }
    }
    std::env::temp_dir().join("fast-dedup-cache.bin")
}

pub fn path_key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

pub fn system_time_to_parts(t: Option<SystemTime>) -> Option<(i64, u32)> {
    let st = t?;
    match st.duration_since(UNIX_EPOCH) {
        Ok(d) => Some((d.as_secs() as i64, d.subsec_nanos())),
        Err(e) => {
            let d = e.duration();
            Some((-(d.as_secs() as i64), d.subsec_nanos()))
        }
    }
}

fn read_cache_file(path: &Path) -> io::Result<HashMap<String, CacheEntry>> {
    let file = File::open(path)?;
    let mut r = BufReader::new(file);

    let mut magic = [0u8; 16];
    r.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid cache magic",
        ));
    }

    let count = read_u64(&mut r)? as usize;
    let mut map = HashMap::with_capacity(count.min(200_000));

    for _ in 0..count {
        let key_len = read_u32(&mut r)? as usize;
        if key_len > 32768 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid key length",
            ));
        }
        let mut key_buf = vec![0u8; key_len];
        r.read_exact(&mut key_buf)?;
        let key = String::from_utf8(key_buf)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid UTF-8 key"))?;

        let size = read_u64(&mut r)?;
        let mtime_secs = read_i64(&mut r)?;
        let mtime_nanos = read_u32(&mut r)?;
        let flags = read_u8(&mut r)?;

        let partial_hash = if (flags & 0x01) != 0 {
            let mut h = [0u8; 32];
            r.read_exact(&mut h)?;
            let is_full = read_u8(&mut r)? != 0;
            Some((h, is_full))
        } else {
            None
        };

        let full_hash = if (flags & 0x02) != 0 {
            let mut h = [0u8; 32];
            r.read_exact(&mut h)?;
            Some(h)
        } else {
            None
        };

        let media_sig = if (flags & 0x04) != 0 {
            let media_kind = read_u8(&mut r)?;
            let width = read_u32(&mut r)?;
            let height = read_u32(&mut r)?;
            let phash = read_u64(&mut r)?;
            let mut quad_rgb = [0u8; 12];
            r.read_exact(&mut quad_rgb)?;
            let duration_ms = read_u64(&mut r)?;
            Some(CachedMediaSig {
                media_kind,
                width,
                height,
                phash,
                quad_rgb,
                duration_ms,
            })
        } else {
            None
        };

        map.insert(
            key,
            CacheEntry {
                size,
                mtime_secs,
                mtime_nanos,
                partial_hash,
                full_hash,
                media_sig,
            },
        );
    }

    Ok(map)
}

fn read_u8<R: Read>(r: &mut R) -> io::Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn read_u32<R: Read>(r: &mut R) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u64<R: Read>(r: &mut R) -> io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

fn read_i64<R: Read>(r: &mut R) -> io::Result<i64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(i64::from_le_bytes(b))
}
