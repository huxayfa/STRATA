//! STRATA filesystem CLI: format, inspect, check, recover and basic file ops.
//!
//! All commands operate exclusively on explicit image file paths. Never pass
//! a real block device or a file containing valuable data: `format` truncates
//! an existing image when `--force` is given, and mutating commands replay the
//! journal on mount.

use std::io::Write;
use std::path::Path;

use strata::cache::CachePolicy;
use strata::cli::{self, Args};
use strata::device::{BlockDevice, FileDevice, FlushTag, TracingDevice, BLOCK_SIZE};
use strata::dir::FT_DIR;
use strata::error::{Error, Result};
use strata::format::FormatOptions;
use strata::fs::{mkfs, Fs, MountOptions};
use strata::fsck;
use strata::inspect;
use strata::stats::json_str;
use strata::util;

type TracedFile = TracingDevice<FileDevice>;

fn main() {
    match run() {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("strata: {e}");
            std::process::exit(1);
        }
    }
}

const USAGE: &str = "\
STRATA — experimental transactional filesystem (userspace image tool)

Usage: strata <command> <image> [args...] [options]

Commands:
  format <image>                    create a fresh image (--blocks N or --size-mib N)
    --journal-blocks N  --inode-count N  --label S  --uuid auto|<32 hex>
    --created-secs N    --force (overwrite existing file)
  inspect <image>                   read-only layout/journal/bitmap/inode dump (--json)
  check <image>                     read-only consistency checker (--json); exit 2 on errors
  recover <image>                   replay pending journal transactions and checkpoint
  ls <image> [path]                 list a directory (--json)
  cat <image> <path> [--out file]   print/read a file's bytes
  get <image> <path> <host-file>    copy an image file to the host
  put <image> <host-file> <path>    copy a host file into the image (create or truncate)
  mkdir <image> <path>              create a directory
  rmdir <image> <path>              remove an empty directory
  rm <image> <path>                 unlink a file (alias: unlink)
  link <image> <existing> <new>     create a hard link
  truncate <image> <path> <size>    set file size in bytes
  stat <image> <path>               show inode metadata (--json)
  df <image>                        show space accounting (--json)
  sync <image>                      flush dirty data and journal state

Common options:
  --cache-blocks N   cache capacity (default 1024 blocks)
  --policy lru|fifo|clock (default lru)
  --json             machine-readable output where supported
  --force            allow overwriting an existing image on format
  --help             print this message

Environment: STRATA_TRACE=1 prints every block read/write/flush to stderr.

Exit codes: 0 success, 1 CLI/I/O/validation error, 2 fsck found errors.
";

fn mount_opts(a: &Args) -> Result<MountOptions> {
    let cache_blocks = a.usize("cache-blocks")?.unwrap_or(1024);
    let policy = match a.flag("policy") {
        Some(s) => cli::parse_policy(s)?,
        None => CachePolicy::Lru,
    };
    Ok(MountOptions {
        cache_blocks,
        cache_policy: policy,
        replay: true,
        clock: strata::fs::Clock::Wall,
    })
}

fn open_rw(path: &str, a: &Args) -> Result<Fs<TracedFile>> {
    let dev = cli::maybe_trace(FileDevice::open(Path::new(path), true)?);
    Fs::open(dev, mount_opts(a)?)
}

fn open_ro(path: &str, a: &Args) -> Result<Fs<TracedFile>> {
    let dev = cli::maybe_trace(FileDevice::open(Path::new(path), false)?);
    Fs::open(dev, mount_opts(a)?)
}

fn write_json_stdout(s: &str) -> Result<()> {
    let mut out = std::io::stdout();
    out.write_all(s.as_bytes())?;
    if !s.ends_with('\n') {
        out.write_all(b"\n")?;
    }
    Ok(())
}

fn run() -> Result<i32> {
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let a = cli::parse(raw)?;
    if a.has("help") || a.pos(0) == Some("help") || a.pos(0).is_none() {
        print!("{USAGE}");
        return Ok(0);
    }
    match a.require_pos(0, "command")? {
        "format" => cmd_format(&a),
        "inspect" => cmd_inspect(&a),
        "check" => cmd_check(&a),
        "recover" => cmd_recover(&a),
        "ls" => cmd_ls(&a),
        "cat" => cmd_cat(&a),
        "get" => cmd_get(&a),
        "put" => cmd_put(&a),
        "mkdir" => cmd_simple_mut(&a, "mkdir", |fs, p| fs.mkdir(p).map(|_| ())),
        "rmdir" => cmd_simple_mut(&a, "rmdir", |fs, p| fs.rmdir(p)),
        "rm" | "unlink" => cmd_simple_mut(&a, "unlink", |fs, p| fs.unlink(p)),
        "link" => cmd_link(&a),
        "truncate" => cmd_truncate(&a),
        "stat" => cmd_stat(&a),
        "df" => cmd_df(&a),
        "sync" => cmd_sync(&a),
        other => Err(Error::InvalidArgument(format!(
            "unknown command {other:?}; use --help"
        ))),
    }
}

fn cmd_format(a: &Args) -> Result<i32> {
    let image = a.require_pos(1, "image path")?;
    let p = Path::new(image);
    let blocks = a.u64("blocks")?;
    let mib = a.u64("size-mib")?;
    let total_blocks = match (blocks, mib) {
        (Some(b), None) => b,
        (None, Some(m)) => m
            .checked_mul(1024 * 1024 / BLOCK_SIZE as u64)
            .ok_or_else(|| Error::InvalidArgument("size-mib overflow".into()))?,
        (Some(_), Some(_)) => {
            return Err(Error::InvalidArgument(
                "use either --blocks or --size-mib, not both".into(),
            ))
        }
        (None, None) => {
            return Err(Error::InvalidArgument(
                "format requires --blocks N or --size-mib N".into(),
            ))
        }
    };
    if p.exists() && !a.has("force") {
        return Err(Error::InvalidArgument(format!(
            "image {image:?} exists; pass --force to overwrite"
        )));
    }
    let uuid = match a.flag("uuid") {
        Some(s) => cli::parse_uuid(s)?,
        None => cli::parse_uuid("auto")?,
    };
    let opts = FormatOptions {
        total_blocks,
        journal_blocks: a.u64("journal-blocks")?,
        inode_count: a.u64("inode-count")?,
        label: a.flag("label").unwrap_or("").to_string(),
        uuid,
        created_secs: a.u64("created-secs")?.unwrap_or_else(util::now_secs),
    };
    let mut dev = cli::maybe_trace(FileDevice::create(p, total_blocks)?);
    let sb = mkfs(&mut dev, &opts)?;
    dev.flush(FlushTag::Manual)?;
    let layout = sb.validate(total_blocks)?;
    if a.has("json") {
        write_json_stdout(&format!(
            "{{\"image\": {}, \"total_blocks\": {}, \"journal_start\": {}, \"journal_blocks\": {}, \"inode_count\": {}, \"data_start\": {}, \"uuid\": {}}}",
            json_str(image),
            total_blocks,
            layout.journal_start,
            layout.journal_blocks,
            layout.inode_count,
            layout.data_start,
            json_str(&util::format_uuid(&sb.uuid))
        ))?;
    } else {
        println!(
            "formatted {image:?}: {} blocks ({} MiB), journal {}..{} ({} blocks), {} inodes, uuid {}",
            total_blocks,
            total_blocks * BLOCK_SIZE as u64 / (1024 * 1024),
            layout.journal_start,
            layout.journal_start + layout.journal_blocks - 1,
            layout.journal_blocks,
            layout.inode_count,
            util::format_uuid(&sb.uuid)
        );
    }
    Ok(0)
}

fn cmd_inspect(a: &Args) -> Result<i32> {
    let image = a.require_pos(1, "image path")?;
    let mut dev = cli::maybe_trace(FileDevice::open(Path::new(image), false)?);
    let rep = inspect::inspect(&mut dev)?;
    if a.has("json") {
        write_json_stdout(&rep.to_json())?;
    } else {
        print!("{}", rep.to_text());
    }
    Ok(0)
}

fn cmd_check(a: &Args) -> Result<i32> {
    let image = a.require_pos(1, "image path")?;
    let mut dev = cli::maybe_trace(FileDevice::open(Path::new(image), false)?);
    let rep = fsck::fsck(&mut dev)?;
    if a.has("json") {
        write_json_stdout(&rep.to_json())?;
    } else {
        println!("{}", rep.summary());
    }
    if rep.ok() {
        Ok(0)
    } else {
        Ok(2)
    }
}

fn cmd_recover(a: &Args) -> Result<i32> {
    let image = a.require_pos(1, "image path")?;
    let fs = open_rw(image, a)?;
    let info = fs.recovery_info().clone();
    let seqs: Vec<String> = info.replayed.iter().map(|s| s.to_string()).collect();
    let fs = fs.unmount()?;
    if a.has("json") {
        write_json_stdout(&format!(
            "{{\"image\": {}, \"clean\": {}, \"replayed\": [{}], \"next_seq\": {}}}",
            json_str(image),
            info.clean,
            seqs.join(", "),
            info.next_seq
        ))?;
    } else {
        println!(
            "recovered {image:?}: clean={} replayed={} next_seq={}",
            info.clean,
            seqs.len(),
            info.next_seq
        );
        if !seqs.is_empty() {
            println!("  replayed seqs: {}", seqs.join(", "));
        }
    }
    let _ = fs.counters();
    Ok(0)
}

fn cmd_ls(a: &Args) -> Result<i32> {
    let image = a.require_pos(1, "image path")?;
    let path = a.pos(2).unwrap_or("/");
    let mut fs = open_ro(image, a)?;
    let entries = fs.readdir_path(path)?;
    let fs = fs.unmount()?;
    if a.has("json") {
        let items: Vec<String> = entries
            .iter()
            .map(|e| {
                format!(
                    "{{\"ino\": {}, \"name\": {}, \"type\": {}}}",
                    e.ino,
                    json_str(&e.name),
                    json_str(if e.ftype == FT_DIR { "dir" } else { "file" })
                )
            })
            .collect();
        write_json_stdout(&format!("[{}]", items.join(", ")))?;
    } else {
        for e in &entries {
            println!(
                "{:<6} {:<10} {}",
                if e.ftype == FT_DIR { "dir" } else { "file" },
                e.ino,
                e.name
            );
        }
    }
    let _ = fs.counters();
    Ok(0)
}

fn cmd_cat(a: &Args) -> Result<i32> {
    let image = a.require_pos(1, "image path")?;
    let path = a.require_pos(2, "file path")?;
    let out = a.flag("out");
    let mut fs = open_ro(image, a)?;
    let data = fs.read_all(path)?;
    let fs = fs.unmount()?;
    match out {
        Some(p) => std::fs::write(p, &data)?,
        None => std::io::stdout().write_all(&data)?,
    }
    let _ = fs.counters();
    Ok(0)
}

fn cmd_get(a: &Args) -> Result<i32> {
    let image = a.require_pos(1, "image path")?;
    let path = a.require_pos(2, "file path")?;
    let host = a.require_pos(3, "host output path")?;
    let mut fs = open_ro(image, a)?;
    let data = fs.read_all(path)?;
    let fs = fs.unmount()?;
    std::fs::write(host, &data)?;
    if a.has("json") {
        write_json_stdout(&format!("{{\"bytes\": {}}}", data.len()))?;
    } else {
        println!("copied {} bytes from {path:?} to {host:?}", data.len());
    }
    let _ = fs.counters();
    Ok(0)
}

fn cmd_put(a: &Args) -> Result<i32> {
    let image = a.require_pos(1, "image path")?;
    let host = a.require_pos(2, "host input path")?;
    let path = a.require_pos(3, "image file path")?;
    let data = std::fs::read(host)?;
    let mut fs = open_rw(image, a)?;
    let ino = match fs.lookup(path) {
        Ok(i) => {
            fs.truncate_ino(i, 0)?;
            i
        }
        Err(Error::NotFound) => fs.create(path)?,
        Err(e) => return Err(e),
    };
    // Chunk writes keep journal transactions bounded (<= 16 data blocks).
    for (i, chunk) in data.chunks(16 * BLOCK_SIZE).enumerate() {
        fs.write_ino(ino, (i * 16 * BLOCK_SIZE) as u64, chunk)?;
    }
    let fs = fs.unmount()?;
    if a.has("json") {
        write_json_stdout(&format!("{{\"bytes\": {}, \"ino\": {}}}", data.len(), ino))?;
    } else {
        println!("wrote {} bytes to {path:?} (ino {ino})", data.len());
    }
    let _ = fs.counters();
    Ok(0)
}

fn cmd_simple_mut<F>(a: &Args, label: &str, op: F) -> Result<i32>
where
    F: FnOnce(&mut Fs<TracedFile>, &str) -> Result<()>,
{
    let image = a.require_pos(1, "image path")?;
    let path = a.require_pos(2, "path")?;
    let mut fs = open_rw(image, a)?;
    op(&mut fs, path)?;
    let fs = fs.unmount()?;
    if a.has("json") {
        write_json_stdout(&format!(
            "{{\"op\": {}, \"path\": {}, \"ok\": true}}",
            json_str(label),
            json_str(path)
        ))?;
    } else {
        println!("{label} {path:?}");
    }
    let _ = fs.counters();
    Ok(0)
}

fn cmd_link(a: &Args) -> Result<i32> {
    let image = a.require_pos(1, "image path")?;
    let existing = a.require_pos(2, "existing path")?;
    let new = a.require_pos(3, "new path")?;
    let mut fs = open_rw(image, a)?;
    fs.link(existing, new)?;
    let fs = fs.unmount()?;
    if a.has("json") {
        write_json_stdout(&format!(
            "{{\"op\": \"link\", \"existing\": {}, \"new\": {}, \"ok\": true}}",
            json_str(existing),
            json_str(new)
        ))?;
    } else {
        println!("linked {existing:?} -> {new:?}");
    }
    let _ = fs.counters();
    Ok(0)
}

fn cmd_truncate(a: &Args) -> Result<i32> {
    let image = a.require_pos(1, "image path")?;
    let path = a.require_pos(2, "path")?;
    let size_str = a
        .pos(3)
        .ok_or_else(|| Error::InvalidArgument("missing size (positional argument 4)".into()))?;
    let size = size_str
        .parse::<u64>()
        .map_err(|_| Error::InvalidArgument(format!("invalid size {size_str:?}")))?;
    let mut fs = open_rw(image, a)?;
    fs.truncate(path, size)?;
    let fs = fs.unmount()?;
    if a.has("json") {
        write_json_stdout(&format!(
            "{{\"path\": {}, \"size\": {}}}",
            json_str(path),
            size
        ))?;
    } else {
        println!("truncated {path:?} to {size} bytes");
    }
    let _ = fs.counters();
    Ok(0)
}

fn cmd_stat(a: &Args) -> Result<i32> {
    let image = a.require_pos(1, "image path")?;
    let path = a.require_pos(2, "path")?;
    let mut fs = open_ro(image, a)?;
    let st = fs.stat(path)?;
    let fs = fs.unmount()?;
    if a.has("json") {
        write_json_stdout(&format!(
            "{{\"ino\": {}, \"type\": {}, \"mode\": {}, \"nlink\": {}, \"size\": {}, \"blocks\": {}, \"generation\": {}, \"atime\": {}, \"mtime\": {}, \"ctime\": {}}}",
            st.ino,
            json_str(if st.itype == strata::inode::TYPE_DIR { "dir" } else { "file" }),
            st.mode,
            st.nlink,
            st.size,
            st.blocks,
            st.generation,
            st.atime,
            st.mtime,
            st.ctime
        ))?;
    } else {
        println!(
            "ino={} type={} mode={:04o} nlink={} size={} blocks={} generation={}",
            st.ino,
            if st.itype == strata::inode::TYPE_DIR {
                "dir"
            } else {
                "file"
            },
            st.mode,
            st.nlink,
            st.size,
            st.blocks,
            st.generation
        );
    }
    let _ = fs.counters();
    Ok(0)
}

fn cmd_df(a: &Args) -> Result<i32> {
    let image = a.require_pos(1, "image path")?;
    let mut fs = open_ro(image, a)?;
    let space = fs.statfs()?;
    let fs = fs.unmount()?;
    if a.has("json") {
        write_json_stdout(&format!(
            "{{\"total_blocks\": {}, \"free_blocks\": {}, \"used_data_blocks\": {}, \"allocated_blocks\": {}, \"fixed_metadata_blocks\": {}, \"inode_count\": {}, \"free_inodes\": {}}}",
            space.total_blocks,
            space.free_blocks,
            space.used_data_blocks,
            space.allocated_blocks,
            space.fixed_metadata_blocks,
            space.inode_count,
            space.free_inodes
        ))?;
    } else {
        println!(
            "blocks: total={} used_data={} free={} allocated={} fixed_metadata={}",
            space.total_blocks,
            space.used_data_blocks,
            space.free_blocks,
            space.allocated_blocks,
            space.fixed_metadata_blocks
        );
        println!(
            "inodes: total={} free={}",
            space.inode_count, space.free_inodes
        );
    }
    let _ = fs.counters();
    Ok(0)
}

fn cmd_sync(a: &Args) -> Result<i32> {
    let image = a.require_pos(1, "image path")?;
    let mut fs = open_rw(image, a)?;
    fs.sync()?;
    let fs = fs.unmount()?;
    if a.has("json") {
        write_json_stdout("{\"synced\": true}")?;
    } else {
        println!("synced {image:?}");
    }
    let _ = fs.counters();
    Ok(0)
}
