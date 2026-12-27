//! DELETE-mode interruption before the pager seals the first journal header.
//! SQLite ignores that file on reopen. Never replay it ourselves. Retire it
//! only if its complete preimages still match an intact committed database.
use super::{Tip, private, same_file, schema, stable, stamp};
use crate::store::{self, Result, files, lines::Version, require};
use rusqlite::{Connection, Transaction, TransactionBehavior, ffi};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{BufReader, Read},
    path::{Path, PathBuf},
};
use uuid::Uuid;

const MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

pub(super) enum Journal {
    Hot,
    Unsealed(Orphan),
}

pub(super) struct Orphan {
    path: PathBuf,
    version: Version,
    header: [u8; 28],
}

fn word(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes[..4].try_into().unwrap())
}

// Inspect before the first SQL read. SQLite itself might otherwise discard
// unknown nonzero magic as an invalid hot journal.
pub(super) fn inspect(db: &Connection, path: &Path, main: Version) -> Result<Journal> {
    let mut name = path.as_os_str().to_owned();
    name.push("-journal");
    let path = PathBuf::from(name);
    let (mut file, version) = private::source(&path)?.ok_or_else(private::changed)?;
    stable((version.dev, version.ino) != (main.dev, main.ino))?;
    let mut header = [0; 28];
    file.read_exact(&mut header)?;
    files::close(file)?;
    stable(private::version(&path)? == Some(version))?;
    let sector = word(&header[20..]);
    let page = word(&header[24..]);
    require((32..=65536).contains(&sector) && sector.is_power_of_two())?;
    require((512..=65536).contains(&page) && page.is_power_of_two())?;
    require(version.size >= u64::from(sector))?;
    let pages = word(&header[16..]);
    require(pages > 0 && u64::from(pages) * u64::from(page) <= main.size)?;
    let companion = Orphan {
        path,
        version,
        header,
    };
    if header[..8] == MAGIC {
        // The pager truncates main to the original page count *before*
        // replaying records. Reject invalid geometry and sealed segments
        // before letting SQLite do any recovery.
        companion.check_records(db, true)?;
        return Ok(Journal::Hot);
    }
    require(header[..12] == [0; 12])?;
    Ok(Journal::Unsealed(companion))
}

impl Orphan {
    pub(super) fn retire(
        &self,
        db: &Connection,
        path: &Path,
        id: Uuid,
        main: Version,
    ) -> Result<()> {
        let tx = Transaction::new_unchecked(db, TransactionBehavior::Exclusive)?;
        stable(stamp(path, true)? == main)?;
        schema::verify_schema(&tx, id)?;
        private::exact_size(&tx, main)?;
        self.check_records(&tx, false)?;
        schema::validate(&tx, path, id, Tip::read(&tx)?, |_, _, _| Ok(()))?;

        let dir = private::parent(path)?;
        let retired = dir.join(format!("unsealed-{}.journal", Uuid::new_v4()));
        stable(private::version(&retired)?.is_none())?;
        stable(stamp(path, true)? == main && private::version(&self.path)? == Some(self.version))?;
        fs::rename(&self.path, &retired)?;
        let saved = private::version(&retired)?.ok_or_else(private::changed)?;
        same_file(self.version, saved)?;
        stable(saved.size == self.version.size && saved.mtime_ns == self.version.mtime_ns)?;
        files::sync_and_close(File::open(dir)?)?;
        stable(stamp(path, false)? == main)?;
        tx.commit()?;
        Ok(())
    }

    fn check_records(&self, db: &Connection, hot: bool) -> Result<()> {
        let pages = word(&self.header[16..]);
        let sector = word(&self.header[20..]) as usize;
        let page = word(&self.header[24..]) as usize;
        let mut original = [0; 100];
        read_main(db, 0, &mut original)?;
        require(original[..16] == *b"SQLite format 3\0" && original[18..20] == [1, 1])?;
        require(page == u16::from_be_bytes([original[16], original[17]]) as usize)?;
        let (file, version) = private::source(&self.path)?.ok_or_else(private::changed)?;
        stable(version == self.version)?;
        let mut input = BufReader::new(file);
        let mut block = vec![0; sector];
        let mut record = vec![0; page + 8];
        let mut current = vec![0; page];
        let mut seen = HashSet::new();
        let mut remaining = version.size;
        let stride = record.len() as u64;
        loop {
            input.read_exact(&mut block)?;
            remaining -= sector as u64;
            if remaining == version.size - sector as u64 {
                stable(block[..28] == self.header)?;
            } else if block[..12] == [0; 12] {
                // A spill can leave a final, unsynced section. SQLite
                // replays only the sealed prefix.
                break;
            }
            require(block[16..28] == self.header[16..28])?;
            // writeJournalHdr repeats the padded *unsealed* header for
            // sectors larger than a page. Only the first copy is sealed.
            for (i, part) in block.chunks(page).enumerate() {
                require(part[28..].iter().all(|&b| b == 0))?;
                if i > 0 {
                    require(part[..12] == [0; 12] && part[12..28] == block[12..28])?;
                }
            }
            let seed = word(&block[12..]);
            let count = if hot {
                require(block[..8] == MAGIC)?;
                u64::from(word(&block[8..]))
            } else {
                require(remaining.is_multiple_of(stride))?;
                remaining / stride
            };
            require(count <= u64::from(pages) && count <= remaining / stride)?;
            for _ in 0..count {
                input.read_exact(&mut record)?;
                let number = word(&record);
                require((1..=pages).contains(&number) && seen.insert(number))?;
                let offset = i64::from(number - 1) * page as i64;
                require(offset != 0x4000_0000)?;
                let image = &record[4..4 + page];
                // SQLite pager_cksum samples every 200th byte from the end.
                let check = (1..page)
                    .rev()
                    .skip(199)
                    .step_by(200)
                    .fold(seed, |sum, i| sum.wrapping_add(u32::from(image[i])));
                require(check == word(&record[4 + page..]))?;
                if !hot {
                    read_main(db, offset, &mut current)?;
                    require(current == image)?;
                } else if number == 1 {
                    original.copy_from_slice(&image[..100]);
                }
            }
            remaining -= count * stride;
            let gap = (sector as u64 - (version.size - remaining) % sector as u64) % sector as u64;
            if remaining < gap + sector as u64 {
                break;
            }
            input.read_exact(&mut block[..gap as usize])?;
            remaining -= gap;
        }
        // The last committed page-1 image has a valid in-header size, even
        // if an interrupted spill has already extended the physical file.
        require(original[..16] == *b"SQLite format 3\0" && original[18..20] == [1, 1])?;
        require(page == u16::from_be_bytes([original[16], original[17]]) as usize)?;
        require(original[24..28] == original[92..96] && word(&original[28..]) == pages)?;
        stable(Version::from(input.get_ref().metadata()?) == version)?;
        files::sync_and_close(input.into_inner())?;
        stable(private::version(&self.path)? == Some(version))
    }
}

// Never open another descriptor on main. Closing it would silently drop
// POSIX locks for the entire process, including our EXCLUSIVE transaction.
fn read_main(db: &Connection, offset: i64, dest: &mut [u8]) -> Result<()> {
    let mut file: *mut ffi::sqlite3_file = std::ptr::null_mut();
    // SAFETY: the borrowed, single-threaded connection owns main's VFS
    // file until the end of this call. FILE_POINTER returns a borrowed
    // sqlite3_file* via the out parameter. No SQLite calls intervene, no
    // pointer escapes and xRead gets exactly the writable slice length.
    unsafe {
        let rc = ffi::sqlite3_file_control(
            db.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_FILE_POINTER,
            std::ptr::addr_of_mut!(file).cast(),
        );
        require(rc == ffi::SQLITE_OK && !file.is_null())?;
        let methods = (*file).pMethods.as_ref().ok_or_else(store::corrupt)?;
        let read = methods.xRead.ok_or_else(store::corrupt)?;
        let len = i32::try_from(dest.len()).map_err(|_| store::corrupt())?;
        require(read(file, dest.as_mut_ptr().cast(), len, offset) == ffi::SQLITE_OK)
    }
}
