//! Virtual machines and their disk images: libvirt (virt-manager, both
//! system-wide and per-user), GNOME Boxes (also as a Flatpak), VirtualBox and
//! quickemu.
//!
//! Reads each tool's own configuration (libvirt domain and pool XML,
//! VirtualBox `.vbox` files, quickemu `.conf` files) to learn which VM uses
//! which disk image, and looks into the folders these tools keep images in
//! to find images no VM uses. Disk images are often "sparse": the file
//! claims a large size but only the parts the VM wrote take space, so each
//! image has a real (allocated) size and an apparent size.

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::cleanup::{PlanItem, Step};
use crate::host::Host;
use crate::suggest::{Risk, Suggestion};
use crate::users::User;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VmTool {
    /// libvirt: virt-manager, `virsh`, Cockpit.
    Libvirt,
    GnomeBoxes,
    VirtualBox,
    Quickemu,
}

impl VmTool {
    pub fn name(self) -> &'static str {
        match self {
            VmTool::Libvirt => "virt-manager",
            VmTool::GnomeBoxes => "GNOME Boxes",
            VmTool::VirtualBox => "VirtualBox",
            VmTool::Quickemu => "quickemu",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Vm {
    pub name: String,
    pub tool: VmTool,
    /// "root" for VMs set up for everyone (libvirt's system connection),
    /// otherwise the user whose VM it is.
    pub owner: String,
    /// The file the VM is defined in.
    pub config: PathBuf,
    /// Disk images and install discs it uses (host paths).
    pub disks: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageFormat {
    Qcow2,
    Raw,
    Vdi,
    Vmdk,
    Vhd,
    Vhdx,
    /// Install disc (CD/DVD image).
    Iso,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskImage {
    pub path: PathBuf,
    /// Who owns the file: a user name, or "root".
    pub owner: String,
    pub format: ImageFormat,
    /// Space it really takes on disk (allocated blocks).
    pub bytes: u64,
    /// Size the file claims to have. Larger than `bytes` for sparse images.
    pub apparent_bytes: u64,
    /// Size of the virtual disk as the VM sees it, when the format says.
    pub virtual_bytes: Option<u64>,
    /// Image this one only stores changes on top of (qcow2 overlays).
    pub backing_file: Option<PathBuf>,
    /// VMs that use it, directly or as the base of an image they use.
    pub used_by: Vec<String>,
    /// In a folder only VM apps use (not e.g. Downloads, which virt-manager
    /// can also use as a storage pool). Only these are offered for cleanup.
    pub in_vm_folder: bool,
    /// True when some VM settings couldn't be read (they need root) and one
    /// of those VMs could be using this image, so "unused" isn't certain.
    pub usage_unknown: bool,
    /// Exact on-disk size and what deleting it frees, when measured
    /// (needs root; see [`crate::exact`]).
    #[serde(default)]
    pub exact: Option<crate::exact::Exact>,
}

impl DiskImage {
    pub fn unused(&self) -> bool {
        self.used_by.is_empty() && !self.usage_unknown
    }

    /// Safe to offer for cleanup: unused, in a VM-only folder, in a home.
    pub fn removable(&self) -> bool {
        self.unused() && self.in_vm_folder && self.owner != "root"
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VmReport {
    pub vms: Vec<Vm>,
    /// Largest first.
    pub images: Vec<DiskImage>,
    /// False if VM settings set up for everyone couldn't be read (needs root).
    pub complete: bool,
}

impl VmReport {
    pub fn bytes(&self) -> u64 {
        self.images.iter().map(|i| i.bytes).sum()
    }
}

/// Where VM definitions and image folders live for one owner.
struct Sources {
    owner: String,
    tool_dirs: Vec<(VmTool, PathBuf, PathBuf)>, // (tool, domain xml dir, pool xml dir)
    image_dirs: Vec<PathBuf>,
    home: Option<PathBuf>,
}

fn sources(users: &[User]) -> Vec<Sources> {
    let mut out = vec![Sources {
        owner: "root".into(),
        tool_dirs: vec![(
            VmTool::Libvirt,
            "/etc/libvirt/qemu".into(),
            "/etc/libvirt/storage".into(),
        )],
        image_dirs: vec![
            "/var/lib/libvirt/images".into(),
            "/var/lib/libvirt/boot".into(),
        ],
        home: None,
    }];
    for u in users.iter().filter(|u| u.uid != 0) {
        let h = &u.home;
        let boxes = h.join(".var/app/org.gnome.Boxes");
        out.push(Sources {
            owner: u.name.clone(),
            tool_dirs: vec![
                (
                    VmTool::Libvirt,
                    h.join(".config/libvirt/qemu"),
                    h.join(".config/libvirt/storage"),
                ),
                (
                    VmTool::GnomeBoxes,
                    boxes.join("config/libvirt/qemu"),
                    boxes.join("config/libvirt/storage"),
                ),
            ],
            image_dirs: vec![
                h.join(".local/share/libvirt/images"),
                h.join(".local/share/gnome-boxes/images"),
                boxes.join("data/gnome-boxes/images"),
            ],
            home: Some(h.clone()),
        });
    }
    out
}

pub fn analyze(host: &Host, users: &[User]) -> VmReport {
    let mut vms = Vec::new();
    // Folders only VM apps use, and other folders VM apps look in
    // (libvirt storage pools, which can be any folder).
    let mut image_dirs: Vec<PathBuf> = Vec::new();
    let mut pool_dirs: Vec<PathBuf> = Vec::new();
    let mut complete = true;
    for s in sources(users) {
        for (tool, dom_dir, pool_dir) in &s.tool_dirs {
            let local = host.path(dom_dir);
            match fs::read_dir(&local) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                // E.g. /etc/libvirt, which only root can open.
                Err(_) => {
                    complete = false;
                    continue;
                }
            }
            // Boxes keeps its VMs in the user's libvirt session, so a VM
            // there whose disk sits in a Boxes folder is a Boxes VM.
            for (config, xml) in xml_files(host, dom_dir) {
                if let Some(vm) = parse_domain(host, &xml, &config, *tool, &s.owner, pool_dir) {
                    vms.push(vm);
                }
            }
            for (_, xml) in xml_files(host, pool_dir) {
                if let Some((_, path)) = parse_pool(&xml) {
                    pool_dirs.push(path);
                }
            }
        }
        image_dirs.extend(s.image_dirs.iter().cloned());
        if let Some(home) = &s.home {
            vbox_vms(host, home, &s.owner, &mut vms, &mut image_dirs);
            quickemu_vms(host, home, &s.owner, &mut vms, &mut image_dirs);
        }
    }
    for vm in &mut vms {
        if vm.tool == VmTool::Libvirt
            && vm
                .disks
                .iter()
                .any(|d| d.to_string_lossy().contains("gnome-boxes"))
        {
            vm.tool = VmTool::GnomeBoxes;
        }
    }

    // Every image a VM names, plus every image file in the folders above.
    let image_dirs = dedup(image_dirs);
    let mut paths: Vec<PathBuf> = vms.iter().flat_map(|v| v.disks.iter().cloned()).collect();
    for d in dedup(image_dirs.iter().cloned().chain(pool_dirs).collect()) {
        for e in fs::read_dir(host.path(&d)).into_iter().flatten().flatten() {
            if e.file_type().is_ok_and(|t| t.is_file()) {
                paths.push(d.join(e.file_name()));
            }
        }
    }
    let mut images: Vec<DiskImage> = dedup(paths)
        .into_iter()
        .filter_map(|p| read_image(host, &p, users))
        .collect();
    for img in &mut images {
        img.in_vm_folder = img
            .path
            .parent()
            .is_some_and(|p| image_dirs.iter().any(|d| d == p));
        for v in vms.iter().filter(|v| v.disks.contains(&img.path)) {
            if !img.used_by.contains(&v.name) {
                img.used_by.push(v.name.clone());
            }
        }
    }
    // Follow backing chains so an overlay's base counts as used too.
    for _ in 0..8 {
        let mut changed = false;
        for i in 0..images.len() {
            let Some(base) = images[i].backing_file.clone() else {
                continue;
            };
            let names = images[i].used_by.clone();
            if let Some(b) = images.iter_mut().find(|b| b.path == base) {
                for n in names {
                    if !b.used_by.contains(&n) {
                        b.used_by.push(n);
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    if !complete {
        for img in images.iter_mut().filter(|i| i.used_by.is_empty()) {
            img.usage_unknown = reachable_by_others(host, &img.path);
        }
    }
    images.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    VmReport {
        vms,
        images,
        complete,
    }
}

fn dedup(v: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    v.into_iter().filter(|p| seen.insert(p.clone())).collect()
}

fn xml_files(host: &Host, dir: &Path) -> Vec<(PathBuf, String)> {
    let mut out: Vec<(PathBuf, String)> = fs::read_dir(host.path(dir))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "xml"))
        .filter_map(|e| {
            let p = dir.join(e.file_name());
            Some((p, crate::host::read_text(&e.path()).ok()?))
        })
        .collect();
    out.sort();
    out
}

/// Could a VM run by another account (libvirt's system VMs run as `qemu`)
/// open this file? Only then can VM settings we couldn't read be using it.
fn reachable_by_others(host: &Host, path: &Path) -> bool {
    let local = host.path(path);
    let open_to_others = |p: &Path, bit: u32| {
        fs::metadata(p).is_ok_and(|m| m.permissions().mode() & bit != 0)
            || rustix::fs::getxattr(p, "system.posix_acl_access", &mut [0u8; 0]).is_ok()
    };
    if !open_to_others(&local, 0o004) {
        return false;
    }
    let mut dir = local.parent();
    while let Some(d) = dir {
        if !open_to_others(d, 0o001) {
            return false;
        }
        if d == host.path(Path::new("/")) {
            break;
        }
        dir = d.parent();
    }
    true
}

// --- Minimal XML reading: enough for libvirt and VirtualBox files. ---

/// Attribute `name` of the tag starting at `tag` (text after `<`).
fn attr(tag: &str, name: &str) -> Option<String> {
    let end = tag.find('>').unwrap_or(tag.len());
    let tag = &tag[..end];
    let mut rest = tag;
    while let Some(i) = rest.find(name) {
        let before = rest[..i].chars().last();
        let after = &rest[i + name.len()..];
        let after_trim = after.trim_start();
        if before.is_some_and(char::is_whitespace) && after_trim.starts_with('=') {
            let v = after_trim[1..].trim_start();
            let q = v.chars().next()?;
            if q == '"' || q == '\'' {
                let v = &v[1..];
                return Some(unescape(&v[..v.find(q)?]));
            }
        }
        rest = &rest[i + name.len()..];
    }
    None
}

fn unescape(s: &str) -> String {
    s.replace("&apos;", "'")
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// The text after each `<name` opening tag (with a word boundary after).
fn tags<'a>(xml: &'a str, name: &str) -> Vec<&'a str> {
    let open = format!("<{name}");
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(j) = xml[i..].find(&open) {
        let start = i + j + open.len();
        if xml[start..].starts_with(|c: char| c.is_whitespace() || c == '>' || c == '/') {
            out.push(&xml[start..]);
        }
        i = start;
    }
    out
}

fn element_text(xml: &str, name: &str) -> Option<String> {
    let t = tags(xml, name).into_iter().next()?;
    let body = &t[t.find('>')? + 1..];
    Some(unescape(body[..body.find('<')?].trim()))
}

/// Pool name and folder, for `dir`-type libvirt storage pools.
fn parse_pool(xml: &str) -> Option<(String, PathBuf)> {
    let pool = tags(xml, "pool").into_iter().next()?;
    if attr(pool, "type").as_deref() != Some("dir") {
        return None;
    }
    let target = tags(xml, "target").into_iter().next()?;
    let path = element_text(target, "path")?;
    Some((element_text(xml, "name")?, PathBuf::from(path)))
}

fn parse_domain(
    host: &Host,
    xml: &str,
    config: &Path,
    tool: VmTool,
    owner: &str,
    pool_dir: &Path,
) -> Option<Vm> {
    let name = element_text(xml, "name")?;
    let mut disks = Vec::new();
    for disk in xml.split("<disk").skip(1) {
        let disk = &disk[..disk.find("</disk>").unwrap_or(disk.len())];
        // The disk itself and any images it's layered on (<backingStore>).
        for src in tags(disk, "source") {
            if let Some(f) = attr(src, "file") {
                disks.push(PathBuf::from(f));
            } else if let (Some(pool), Some(vol)) = (attr(src, "pool"), attr(src, "volume")) {
                let dir = xml_files(host, pool_dir)
                    .into_iter()
                    .filter_map(|(_, x)| parse_pool(&x))
                    .find(|(n, _)| *n == pool)
                    .map(|(_, d)| d);
                if let Some(d) = dir.filter(|_| !vol.contains('/')) {
                    disks.push(d.join(vol));
                }
            }
        }
    }
    Some(Vm {
        name,
        tool,
        owner: owner.into(),
        config: config.to_path_buf(),
        disks: disks.into_iter().map(normalize).collect(),
    })
}

/// Resolve `.`/`..` lexically so the same file always has the same path.
fn normalize(p: PathBuf) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

fn vbox_vms(host: &Host, home: &Path, owner: &str, vms: &mut Vec<Vm>, dirs: &mut Vec<PathBuf>) {
    // Registered machines, plus anything in the default folder.
    let mut files: Vec<PathBuf> = Vec::new();
    for reg in [
        ".config/VirtualBox/VirtualBox.xml",
        ".VirtualBox/VirtualBox.xml",
    ] {
        if let Ok(x) = crate::host::read_text(&host.path(&home.join(reg))) {
            files.extend(
                tags(&x, "MachineEntry")
                    .into_iter()
                    .filter_map(|t| attr(t, "src"))
                    .map(|s| home.join(s)),
            );
        }
    }
    let default = home.join("VirtualBox VMs");
    for e in fs::read_dir(host.path(&default))
        .into_iter()
        .flatten()
        .flatten()
    {
        let dir = default.join(e.file_name());
        for f in fs::read_dir(e.path()).into_iter().flatten().flatten() {
            if f.path().extension().is_some_and(|x| x == "vbox") {
                files.push(dir.join(f.file_name()));
            }
        }
    }
    for f in dedup(files) {
        let Ok(x) = crate::host::read_text(&host.path(&f)) else {
            continue;
        };
        let Some(dir) = f.parent() else { continue };
        let Some(name) = tags(&x, "Machine")
            .into_iter()
            .next()
            .and_then(|t| attr(t, "name"))
        else {
            continue;
        };
        let mut disks = Vec::new();
        for t in tags(&x, "HardDisk").into_iter().chain(tags(&x, "Image")) {
            if let Some(loc) = attr(t, "location") {
                disks.push(normalize(dir.join(loc)));
            }
        }
        dirs.push(dir.to_path_buf());
        dirs.push(dir.join("Snapshots"));
        vms.push(Vm {
            name,
            tool: VmTool::VirtualBox,
            owner: owner.into(),
            config: f,
            disks,
        });
    }
}

fn quickemu_vms(host: &Host, home: &Path, owner: &str, vms: &mut Vec<Vm>, dirs: &mut Vec<PathBuf>) {
    // quickget writes `<vm>.conf` next to a `<vm>/` folder, wherever it was
    // run; look in the home folder and the usual VM folders.
    for d in ["", "VMs", "vms", "Quickemu", "quickemu", "VirtualMachines"] {
        let dir = home.join(d);
        for e in fs::read_dir(host.path(&dir))
            .into_iter()
            .flatten()
            .flatten()
        {
            let p = e.path();
            if p.extension().is_none_or(|x| x != "conf")
                || !e.file_type().is_ok_and(|t| t.is_file())
            {
                continue;
            }
            let Ok(text) = crate::host::read_text(&p) else {
                continue;
            };
            if !text
                .lines()
                .any(|l| l.trim_start().starts_with("guest_os="))
            {
                continue;
            }
            let mut disks = Vec::new();
            for line in text.lines() {
                let Some((k, v)) = line.trim().split_once('=') else {
                    continue;
                };
                if matches!(k, "disk_img" | "iso" | "fixed_iso" | "img" | "floppy") {
                    let v = v.trim().trim_matches('"').trim_matches('\'');
                    if v.is_empty() {
                        continue;
                    }
                    let disk = normalize(dir.join(v));
                    // The VM's own folder, which quickget names after the VM
                    // (not the folder the .conf is in, nor wherever its
                    // install disc is).
                    if k == "disk_img"
                        && let Some(parent) = disk.parent()
                        && parent != dir
                    {
                        dirs.push(parent.to_path_buf());
                    }
                    disks.push(disk);
                }
            }
            vms.push(Vm {
                name: p
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
                tool: VmTool::Quickemu,
                owner: owner.into(),
                config: dir.join(e.file_name()),
                disks,
            });
        }
    }
}

// --- Image files ---

fn read_image(host: &Host, path: &Path, users: &[User]) -> Option<DiskImage> {
    let local = host.path(path);
    let md = fs::metadata(&local).ok()?;
    if !md.is_file() {
        return None;
    }
    let mut head = [0u8; 512];
    let mut iso = [0u8; 5];
    let mut n = 0;
    let mut f = crate::host::open_file(&local).ok();
    if let Some(f) = f.as_mut() {
        n = f.read(&mut head).unwrap_or(0);
        if f.seek(SeekFrom::Start(0x8001)).is_ok() && f.read_exact(&mut iso).is_err() {
            iso = [0; 5];
        }
    }
    let head = &head[..n];
    let be64 = |o: usize| {
        head.get(o..o + 8)
            .map(|b| u64::from_be_bytes(b.try_into().unwrap()))
    };
    let le64 = |o: usize| {
        head.get(o..o + 8)
            .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
    };
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let mut backing_file = None;
    let (format, virtual_bytes) = if head.starts_with(b"QFI\xfb") {
        // qcow2 header: backing file offset (u64) and length (u32) at 8 and
        // 16, virtual size at 24, all big-endian.
        if let (Some(off), Some(len)) = (be64(8), head.get(16..20)) {
            let len = u32::from_be_bytes(len.try_into().unwrap()) as usize;
            if off > 0 && (1..4096).contains(&len) {
                let mut buf = vec![0u8; len];
                if let Some(f) = f.as_mut()
                    && f.seek(SeekFrom::Start(off)).is_ok()
                    && f.read_exact(&mut buf).is_ok()
                {
                    let b = PathBuf::from(String::from_utf8_lossy(&buf).into_owned());
                    let dir = path.parent().unwrap_or(Path::new("/"));
                    backing_file = Some(normalize(dir.join(b)));
                }
            }
        }
        (ImageFormat::Qcow2, be64(24))
    } else if head.get(0x40..0x44) == Some(&0xbeda107fu32.to_le_bytes()) {
        (ImageFormat::Vdi, le64(0x170))
    } else if head.starts_with(b"KDMV") {
        (ImageFormat::Vmdk, le64(12).map(|s| s * 512))
    } else if head.starts_with(b"vhdxfile") {
        (ImageFormat::Vhdx, None)
    } else if head.starts_with(b"conectix") {
        (ImageFormat::Vhd, be64(48))
    } else if &iso == b"CD001" {
        (ImageFormat::Iso, Some(md.len()))
    } else {
        // Unreadable files are only recognised by name.
        match ext.as_str() {
            "qcow2" if n == 0 => (ImageFormat::Qcow2, None),
            "vdi" if n == 0 => (ImageFormat::Vdi, None),
            "vmdk" if n == 0 => (ImageFormat::Vmdk, None),
            "iso" if n == 0 => (ImageFormat::Iso, Some(md.len())),
            "img" | "raw" => (ImageFormat::Raw, Some(md.len())),
            _ => return None,
        }
    };
    let owner = users
        .iter()
        .filter(|u| u.uid != 0)
        .find(|u| path.starts_with(&u.home))
        .map_or("root".to_string(), |u| u.name.clone());
    Some(DiskImage {
        path: path.to_path_buf(),
        owner,
        format,
        bytes: md.blocks() * 512,
        apparent_bytes: md.len(),
        virtual_bytes,
        backing_file,
        used_by: Vec::new(),
        in_vm_folder: false,
        usage_unknown: false,
        exact: None,
    })
}

// --- Suggestions and cleanup ---

pub fn suggestions(r: &VmReport) -> Vec<Suggestion> {
    let mut by_user: Vec<(String, Vec<&DiskImage>)> = Vec::new();
    for img in r.images.iter().filter(|i| i.removable()) {
        match by_user.iter_mut().find(|(u, _)| *u == img.owner) {
            Some((_, v)) => v.push(img),
            None => by_user.push((img.owner.clone(), vec![img])),
        }
    }
    if by_user.is_empty() {
        return Vec::new();
    }
    let all: Vec<&DiskImage> = by_user
        .iter()
        .flat_map(|(_, v)| v.iter().copied())
        .collect();
    vec![Suggestion {
        kind: "vm-unused-images".into(),
        title: format!("{} virtual machine disks no VM uses", all.len()),
        detail: "Virtual machines (VMs) are computers simulated inside yours; each keeps its \
                 hard drive in a big file (a disk image). These images sit in folders only VM \
                 apps use, but no VM you have set up uses them: often leftovers from deleted \
                 VMs, or install discs. They may still hold files, so check the list. They go \
                 to the Trash, so you can restore them; the space is freed once you empty the \
                 trash."
            .into(),
        risk: Risk::Caution,
        bytes: all.iter().map(|i| i.bytes).sum(),
        items: all
            .iter()
            .map(|i| format!("{} ({})", i.path.display(), crate::report::human(i.bytes)))
            .collect(),
        actions: by_user
            .into_iter()
            .map(|(user, v)| crate::cleanup::Action::TrashVmImages {
                user,
                paths: v.iter().map(|i| i.path.clone()).collect(),
            })
            .collect(),
    }]
}

/// Plan moving unused images of `user` to their trash. Each path must be an
/// image found right now, owned by `user`, used by no VM (with every VM's
/// settings readable or unable to reach it) and not open in any program.
pub fn plan_trash(
    host: &Host,
    user: &User,
    paths: &[PathBuf],
    items: &mut Vec<PlanItem>,
    steps: &mut Vec<Step>,
) -> Result<()> {
    let r = analyze(host, std::slice::from_ref(user));
    let open = open_files(host);
    for p in paths {
        let Some(img) = r.images.iter().find(|i| &i.path == p) else {
            bail!(
                "{} isn't a virtual machine disk Gigamap knows about",
                p.display()
            );
        };
        if img.owner != user.name {
            bail!("{} isn't {}'s", p.display(), user.name);
        }
        if !img.in_vm_folder {
            bail!(
                "{} isn't in a folder only virtual machine apps use",
                p.display()
            );
        }
        if !img.used_by.is_empty() {
            bail!("{} is used by {}", p.display(), img.used_by.join(", "));
        }
        if img.usage_unknown {
            bail!(
                "{} might be used by a VM set up for everyone; check with --root",
                p.display()
            );
        }
        if open.contains(&host.path(p)) {
            bail!("{} is open in a running program", p.display());
        }
        items.push(PlanItem {
            label: p.display().to_string(),
            bytes: img.bytes,
        });
        steps.push(Step::Trash(p.clone()));
    }
    Ok(())
}

/// Files open in processes we can see (our own, or all as root).
fn open_files(host: &Host) -> HashSet<PathBuf> {
    let mut out = HashSet::new();
    for p in fs::read_dir(host.path(Path::new("/proc")))
        .into_iter()
        .flatten()
        .flatten()
    {
        for fd in fs::read_dir(p.path().join("fd"))
            .into_iter()
            .flatten()
            .flatten()
        {
            if let Ok(t) = fs::read_link(fd.path()) {
                out.insert(t);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_home() -> (PathBuf, Host, User) {
        let root = std::env::temp_dir().join(format!("gigamap-vms-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = PathBuf::from("/var/home/t");
        let h = root.join("var/home/t");
        fs::create_dir_all(h.join(".config/libvirt/qemu")).unwrap();
        fs::create_dir_all(h.join(".config/libvirt/storage")).unwrap();
        fs::create_dir_all(h.join(".local/share/libvirt/images")).unwrap();
        fs::create_dir_all(h.join("VMs/pool")).unwrap();
        // A qcow2 overlay on a base image, used by a VM through a pool volume.
        let mut overlay = b"QFI\xfb\0\0\0\x03".to_vec();
        overlay.extend(64u64.to_be_bytes()); // backing file name offset
        overlay.extend(8u32.to_be_bytes()); // and length
        overlay.extend([0u8; 4]);
        overlay.extend((10u64 << 30).to_be_bytes()); // 10 GiB virtual
        overlay.resize(64, 0);
        overlay.extend(b"base.img");
        fs::write(h.join("VMs/pool/vm.qcow2"), &overlay).unwrap();
        fs::write(h.join("VMs/pool/base.img"), [0u8; 100]).unwrap();
        fs::write(h.join("VMs/pool/old.img"), [0u8; 100]).unwrap();
        fs::write(h.join("VMs/pool/notes.txt"), b"hi").unwrap();
        fs::write(
            h.join(".local/share/libvirt/images/spare.qcow2"),
            b"QFI\xfb",
        )
        .unwrap();
        fs::write(
            h.join(".config/libvirt/storage/p.xml"),
            "<pool type='dir'><name>p</name><target><path>/var/home/t/VMs/pool</path></target></pool>",
        )
        .unwrap();
        fs::write(
            h.join(".config/libvirt/qemu/a.xml"),
            "<domain type='kvm'><name>Test &amp; VM</name><devices>\
             <disk type='volume' device='disk'><source pool='p' volume='vm.qcow2'/></disk>\
             </devices></domain>",
        )
        .unwrap();
        let user = User {
            name: "t".into(),
            uid: 4242,
            home,
        };
        (root.clone(), Host::new(root), user)
    }

    #[test]
    fn finds_which_vm_uses_which_image() {
        let (root, host, user) = fake_home();
        let r = analyze(&host, std::slice::from_ref(&user));
        let get = |n: &str| r.images.iter().find(|i| i.path.ends_with(n)).unwrap();
        assert_eq!(r.vms.len(), 1);
        assert_eq!(r.vms[0].name, "Test & VM");
        assert_eq!(get("vm.qcow2").used_by, ["Test & VM"]);
        assert_eq!(get("vm.qcow2").virtual_bytes, Some(10 << 30));
        // The base of a used overlay is used too.
        assert_eq!(get("base.img").used_by, ["Test & VM"]);
        // A storage pool can be any folder (e.g. Downloads): files there
        // that no VM uses are listed, but never offered for cleanup.
        assert!(get("old.img").unused() && !get("old.img").removable());
        assert!(get("spare.qcow2").removable());
        assert_eq!(suggestions(&r)[0].items.len(), 1);
        assert!(!r.images.iter().any(|i| i.path.ends_with("notes.txt")));

        let mut items = Vec::new();
        let mut steps = Vec::new();
        let used = vec![user.home.join("VMs/pool/base.img")];
        assert!(plan_trash(&host, &user, &used, &mut items, &mut steps).is_err());
        let outside = vec![user.home.join("VMs/pool/notes.txt")];
        assert!(plan_trash(&host, &user, &outside, &mut items, &mut steps).is_err());
        let pool = vec![user.home.join("VMs/pool/old.img")];
        assert!(plan_trash(&host, &user, &pool, &mut items, &mut steps).is_err());
        let ok = vec![user.home.join(".local/share/libvirt/images/spare.qcow2")];
        plan_trash(&host, &user, &ok, &mut items, &mut steps).unwrap();
        assert_eq!(steps.len(), 1);
        fs::remove_dir_all(root).unwrap();
    }
}
