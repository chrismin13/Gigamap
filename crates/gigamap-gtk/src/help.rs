//! Short definitions for the terms the app uses, with optional technical
//! detail.

use adw::prelude::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Term {
    ExactSizes,
    ExclusiveSize,
    Snapshot,
    Subvolume,
    Runtime,
    Sdk,
    Pinned,
    SystemVersion,
    LayeredPackages,
    Container,
    ContainerImage,
    DockerVolume,
    BuildCache,
    Metadata,
    Balance,
    SparseDisk,
    ShaderCache,
    CrashDump,
    HardLink,
    TrashVsDelete,
    Btrfs,
    OnDisk,
    Unallocated,
    GlobalReserve,
    FreeSpace,
    Margin,
    DeletedInUse,
    SharedCopies,
    OsImage,
    OsRepository,
    LiveApply,
    Checksum,
}

impl Term {
    pub const ALL: &'static [Term] = &[
        Term::ExactSizes,
        Term::ExclusiveSize,
        Term::Snapshot,
        Term::Subvolume,
        Term::Runtime,
        Term::Sdk,
        Term::Pinned,
        Term::SystemVersion,
        Term::LayeredPackages,
        Term::Container,
        Term::ContainerImage,
        Term::DockerVolume,
        Term::BuildCache,
        Term::Metadata,
        Term::Balance,
        Term::SparseDisk,
        Term::ShaderCache,
        Term::CrashDump,
        Term::HardLink,
        Term::TrashVsDelete,
        Term::Btrfs,
        Term::OnDisk,
        Term::Unallocated,
        Term::GlobalReserve,
        Term::FreeSpace,
        Term::Margin,
        Term::DeletedInUse,
        Term::SharedCopies,
        Term::OsImage,
        Term::OsRepository,
        Term::LiveApply,
        Term::Checksum,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Term::ExactSizes => "Exact sizes",
            Term::ExclusiveSize => "Frees",
            Term::Snapshot => "Snapshot",
            Term::Subvolume => "Subvolume",
            Term::Runtime => "Flatpak runtime",
            Term::Sdk => "SDK",
            Term::Pinned => "Pinned",
            Term::SystemVersion => "System version",
            Term::LayeredPackages => "Layered packages",
            Term::Container => "Container",
            Term::ContainerImage => "Container image",
            Term::DockerVolume => "Docker volume",
            Term::BuildCache => "Build cache",
            Term::Metadata => "Metadata",
            Term::Balance => "Balance",
            Term::SparseDisk => "Sparse disk image",
            Term::ShaderCache => "Shader cache",
            Term::CrashDump => "Crash dump",
            Term::HardLink => "Hard link",
            Term::TrashVsDelete => "Trash or delete",
            Term::Btrfs => "Btrfs",
            Term::OnDisk => "On disk vs. counted",
            Term::Unallocated => "Unallocated",
            Term::GlobalReserve => "Global reserve",
            Term::FreeSpace => "Free (estimate)",
            Term::Margin => "Margin (±)",
            Term::DeletedInUse => "Deleted, still open",
            Term::SharedCopies => "Shared copies (reflinks)",
            Term::OsImage => "System image",
            Term::OsRepository => "OS repository",
            Term::LiveApply => "Live-apply leftover",
            Term::Checksum => "Checksum",
        }
    }

    pub fn summary(self) -> &'static str {
        match self {
            Term::ExactSizes => {
                "Measured by sampling the disk as root. Counts compression, shared data, \
                 snapshots and protected folders. Without it, sizes are folder totals."
            }
            Term::ExclusiveSize => {
                "Space freed by deleting only this item. Smaller than its size when data is \
                 shared with other items or snapshots."
            }
            Term::Snapshot => {
                "A read-only copy of a subvolume at one point in time. Uses space only for \
                 data changed since."
            }
            Term::Subvolume => {
                "An independently mountable part of a btrfs filesystem. Subvolumes share free \
                 space; snapshots are subvolumes."
            }
            Term::Runtime => "Libraries shared by Flatpak apps, stored once.",
            Term::Sdk => "Compilers and headers for building Flatpak apps. Not needed to run them.",
            Term::Pinned => "Kept until unpinned; automatic cleanup skips it.",
            Term::SystemVersion => {
                "A complete read-only OS image (ostree deployment). The previous one is kept \
                 for rollback and can be chosen at boot."
            }
            Term::LayeredPackages => "RPM packages added on top of the base image with rpm-ostree.",
            Term::Container => "An isolated Linux userspace: Podman, Docker, Distrobox or Toolbox.",
            Term::ContainerImage => {
                "The read-only layers a container is created from. Layers are shared between \
                 images."
            }
            Term::DockerVolume => "Persistent container data managed by Docker.",
            Term::BuildCache => {
                "Layers kept by Docker to speed up builds. Clearing it keeps images and containers."
            }
            Term::Metadata => {
                "Btrfs file records: names, permissions and extent locations. Usually stored \
                 twice (DUP)."
            }
            Term::Balance => {
                "Rewrites mostly empty btrfs chunks so their space returns to the unallocated \
                 pool. Deletes nothing."
            }
            Term::SparseDisk => {
                "A disk image that only uses space for blocks the guest has written."
            }
            Term::ShaderCache => "Compiled GPU shaders. Steam rebuilds them when needed.",
            Term::CrashDump => "Memory of a crashed process, saved for debugging.",
            Term::HardLink => {
                "One file under several names. Space is freed only when every name is deleted."
            }
            Term::TrashVsDelete => {
                "Personal data goes to the Trash and can be restored; space is freed when the \
                 Trash is emptied. Caches and logs are deleted."
            }
            Term::Btrfs => {
                "Copy-on-write filesystem with compression, snapshots and shared extents."
            }
            Term::OnDisk => {
                "Counted adds up file sizes. On disk is the real space, after compression and sharing."
            }
            Term::Unallocated => {
                "Space not yet reserved for data or metadata. When it runs out, metadata can't grow."
            }
            Term::GlobalReserve => {
                "Space btrfs keeps to delete files when full. Not usable for files."
            }
            Term::FreeSpace => {
                "Room left in data chunks plus unallocated space. Compression changes what really fits."
            }
            Term::Margin => {
                "Exact sizes are sampled. The real size is within ± of the number, 95% of the time."
            }
            Term::DeletedInUse => "Deleted files a program still has open. Freed when it closes.",
            Term::SharedCopies => {
                "Copies share stored data until one changes. Deleting one frees nothing while another remains."
            }
            Term::OsImage => "The published image updates come from. Rebasing switches it.",
            Term::OsRepository => {
                "One store for every system version's files. Shared files are stored once."
            }
            Term::LiveApply => {
                "Files from changes applied without restarting. Safe to remove when left behind."
            }
            Term::Checksum => "Fingerprint of this exact system version.",
        }
    }

    pub fn detail(self) -> Option<&'static str> {
        match self {
            Term::ExactSizes => Some(
                "Random physical offsets are resolved with LOGICAL_INO (as in btdu); margins \
                 are 95% confidence.",
            ),
            Term::ExclusiveSize => Some(
                "Extents referenced only by this item. Deleting two items that share extents \
                 can free more than the sum of their values.",
            ),
            Term::Metadata => Some(
                "With no unallocated space and metadata near 100%, btrfs returns ENOSPC even \
                 when data space is free.",
            ),
            Term::SparseDisk => Some(
                "Shown: allocated size (st_blocks × 512), apparent size (st_size) and virtual \
                 size (qcow2 header).",
            ),
            Term::SystemVersion => Some(
                "Objects in /sysroot/ostree/repo are hard-linked into /ostree/deploy; files \
                 identical across versions are stored once.",
            ),
            Term::Balance => {
                Some("Filtered (-dusage=0→5→10→20): only rewrites chunks below that fill.")
            }
            Term::OnDisk => {
                Some("Counted: Σ st_blocks × 512 (hard links once). On disk: extent sampling.")
            }
            Term::Unallocated => {
                Some("Device size minus all block groups, from /sys/fs/btrfs/UUID/allocation.")
            }
            Term::FreeSpace => Some("Like “Free (estimated)” in `btrfs filesystem usage`."),
            Term::Margin => Some("1.96 × √(p(1−p)/n) × sampled space."),
            Term::OsRepository => Some("/sysroot/ostree/repo, SHA-256 content-addressed objects."),
            Term::LiveApply => {
                Some("Ref rpmostree/live-apply; removed, then `rpm-ostree cleanup -b`.")
            }
            Term::Checksum => Some("SHA-256 of the ostree commit."),
            Term::SharedCopies => {
                Some("Found with FIEMAP or LOGICAL_INO; deduped with FIDEDUPERANGE.")
            }
            _ => None,
        }
    }
}

/// A compact "What's this?" button that opens an inline explanation popover.
pub fn help_button(term: Term) -> gtk::MenuButton {
    let body = gtk::Box::new(gtk::Orientation::Vertical, 6);
    body.add_css_class("help-popover-box");

    let title = gtk::Label::builder()
        .label(term.title())
        .xalign(0.0)
        .wrap(true)
        .max_width_chars(38)
        .build();
    title.add_css_class("heading");
    body.append(&title);

    let summary = gtk::Label::builder()
        .label(term.summary())
        .xalign(0.0)
        .wrap(true)
        .max_width_chars(42)
        .build();
    body.append(&summary);

    if let Some(extra) = term.detail() {
        let sep = gtk::Separator::new(gtk::Orientation::Horizontal);
        sep.set_margin_top(2);
        sep.set_margin_bottom(2);
        body.append(&sep);

        let detail = gtk::Label::builder()
            .label(extra)
            .xalign(0.0)
            .wrap(true)
            .max_width_chars(42)
            .build();
        detail.add_css_class("dim-label");
        detail.add_css_class("caption");
        body.append(&detail);
    }

    let pop = gtk::Popover::builder().child(&body).build();

    let btn = gtk::MenuButton::builder()
        .icon_name("help-about-symbolic")
        .popover(&pop)
        .tooltip_text(term.title())
        .valign(gtk::Align::Center)
        .build();
    btn.add_css_class("flat");
    btn.add_css_class("circular");
    btn
}

/// Show a full glossary dialog explaining every term Gigamap uses.
pub fn show_glossary(parent: &adw::ApplicationWindow) {
    let header = adw::HeaderBar::new();

    let list_box = gtk::Box::new(gtk::Orientation::Vertical, 18);
    list_box.set_margin_top(18);
    list_box.set_margin_bottom(24);
    list_box.set_margin_start(12);
    list_box.set_margin_end(12);

    let group = adw::PreferencesGroup::new();
    for &term in Term::ALL {
        let mut subtitle = term.summary().to_string();
        if let Some(d) = term.detail() {
            subtitle.push_str("\n\n");
            subtitle.push_str(d);
        }
        let row = adw::ActionRow::builder()
            .title(term.title())
            .subtitle(subtitle)
            .use_markup(false)
            .build();
        group.add(&row);
    }
    list_box.append(&group);

    let clamp = adw::Clamp::builder()
        .maximum_size(640)
        .child(&list_box)
        .build();
    let scroller = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&clamp)
        .build();

    let tv = adw::ToolbarView::new();
    tv.add_top_bar(&header);
    tv.set_content(Some(&scroller));

    let dialog = adw::Dialog::builder()
        .title("Glossary")
        .content_width(600)
        .content_height(640)
        .child(&tv)
        .build();
    dialog.present(Some(parent));
}
