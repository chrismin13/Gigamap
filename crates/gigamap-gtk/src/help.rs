//! Plain-English explanations for every advanced term shown in the app.
//!
//! Every term has a short explanation for everyday users and an optional
//! deeper note for power users.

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
    ];

    pub fn title(self) -> &'static str {
        match self {
            Term::ExactSizes => "Exact sizes",
            Term::ExclusiveSize => "“Frees” (exclusive space)",
            Term::Snapshot => "Snapshot",
            Term::Subvolume => "Storage area (subvolume)",
            Term::Runtime => "Flatpak runtime",
            Term::Sdk => "Developer kit (SDK)",
            Term::Pinned => "Pinned",
            Term::SystemVersion => "System version (deployment)",
            Term::LayeredPackages => "Layered packages",
            Term::Container => "Container / Distrobox / Toolbox",
            Term::ContainerImage => "Container image",
            Term::DockerVolume => "Docker volume",
            Term::BuildCache => "Build cache",
            Term::Metadata => "Records of your files (metadata)",
            Term::Balance => "Disk balance",
            Term::SparseDisk => "Sparse disk image",
            Term::ShaderCache => "Shader cache",
            Term::CrashDump => "Crash dump",
            Term::HardLink => "Shared file (hard link)",
            Term::TrashVsDelete => "Trash vs. permanent delete",
            Term::Btrfs => "Btrfs",
        }
    }

    /// Plain explanation for everyday users.
    pub fn summary(self) -> &'static str {
        match self {
            Term::ExactSizes => {
                "Without your password, Gigamap adds up folder sizes it can open. Unlocking \
                 exact sizes lets it sample the disk directly so compression, shared files, \
                 snapshots and protected folders are all counted accurately."
            }
            Term::ExclusiveSize => {
                "How much space deleting only this item would actually give back. When data is \
                 shared with another app, container or snapshot, “frees” is smaller than the total \
                 size."
            }
            Term::Snapshot => {
                "A saved copy of how part of your disk looked at one moment, so you can go back \
                 to it. Snapshots only take space for what has changed since they were taken."
            }
            Term::Subvolume => {
                "Btrfs divides one disk into independent areas called subvolumes (for example, \
                 one for the system and one for your home folder). They share the same pool of \
                 free space, and snapshots are subvolumes too."
            }
            Term::Runtime => {
                "Shared building blocks (like the GNOME or KDE libraries) that Flatpak apps need \
                 in order to run. Several apps share one runtime so it is only stored once."
            }
            Term::Sdk => {
                "A Software Development Kit: extra headers and tools used to compile Flatpak apps. \
                 Normal apps do not need an SDK just to run, even if they list one."
            }
            Term::Pinned => {
                "Marked to be kept permanently so automatic cleanups never remove it. You (or your \
                 distribution) can pin a system version to keep a known-good fallback, or pin a \
                 Flatpak runtime."
            }
            Term::SystemVersion => {
                "Atomic Linux keeps complete, read-only copies of the operating system (usually \
                 the one running now and the previous one). If an update breaks something, you \
                 can pick the previous version at startup."
            }
            Term::LayeredPackages => {
                "Extra RPM packages you installed on top of the base atomic system with \
                 rpm-ostree. They are rebuilt into each new system version when you update."
            }
            Term::Container => {
                "An isolated Linux environment (such as a Distrobox, Toolbox, Podman or Docker \
                 container) with its own tools and packages, kept separate from the main system."
            }
            Term::ContainerImage => {
                "The read-only base template a container is created from. Multiple containers can \
                 share the same image layers; an unused image is one no container currently needs."
            }
            Term::DockerVolume => {
                "A folder managed by Docker to store a container's data outside the container \
                 itself, so the data survives when the container is replaced."
            }
            Term::BuildCache => {
                "Temporary layers Docker saves while building images so future builds are faster. \
                 Clearing it never deletes your containers or finished images."
            }
            Term::Metadata => {
                "The index btrfs keeps to track file names, folders, timestamps, permissions and \
                 where every block sits on disk. It is usually stored in two copies (DUP) for \
                 safety."
            }
            Term::Balance => {
                "A safe btrfs maintenance step that reorganises mostly empty space chunks so \
                 allocated space can be handed back to the shared pool. It does not delete files."
            }
            Term::SparseDisk => {
                "A virtual machine disk that appears large to the guest OS (for example 100 GiB) \
                 but only uses disk space for parts that have actually been written to."
            }
            Term::ShaderCache => {
                "Pre-compiled graphics shaders that Steam downloads or builds so games don't \
                 stutter. Clearing them is safe: Steam recreates them the next time you play."
            }
            Term::CrashDump => {
                "A saved memory snapshot written by the system when a program crashes, useful \
                 only for debugging that crash."
            }
            Term::HardLink => {
                "One file on disk that appears under more than one name or folder. Deleting one \
                 name frees nothing until every other name pointing to it is gone too."
            }
            Term::TrashVsDelete => {
                "Personal data (like uninstalled app settings or unused VM disks) is moved to \
                 your Trash so you can restore it; space is freed when you empty the Trash. \
                 Caches and logs are deleted right away because they are recreated automatically."
            }
            Term::Btrfs => {
                "The modern Linux filesystem used by Fedora Silverblue, Kinoite and Bazzite. It \
                 supports transparent compression, instant snapshots, and sharing identical data \
                 blocks between files."
            }
        }
    }

    /// Extra detail for power users.
    pub fn detail(self) -> Option<&'static str> {
        match self {
            Term::ExactSizes => Some(
                "Uses btrfs extent sampling (like btdu): picks random physical offsets in data \
                 chunks and resolves them with LOGICAL_INO to attribute compressed and shared \
                 extents with a 95% confidence margin.",
            ),
            Term::ExclusiveSize => Some(
                "Corresponds to extents referenced only by this item or category. Deleting two \
                 items that share extents can free more than the sum of their individual \
                 exclusive sizes.",
            ),
            Term::Metadata => Some(
                "If unallocated disk space hits 0 while metadata fill approaches 100%, btrfs \
                 returns ENOSPC even when gigabytes of data space look free.",
            ),
            Term::SparseDisk => Some(
                "Gigamap shows on-disk allocation (st_blocks × 512) alongside apparent file \
                 length (st_size) and virtual capacity (from the qcow2 header).",
            ),
            Term::SystemVersion => Some(
                "Stored in /sysroot/ostree/repo as content-addressed objects hard-linked into \
                 /ostree/deploy. Identical files across versions are stored once.",
            ),
            Term::Balance => Some(
                "Filtered balance (e.g. -dusage=10) only rewrites chunks that are less than 10% \
                 full, keeping it fast and low-impact.",
            ),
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
        .icon_name("dialog-question-symbolic")
        .popover(&pop)
        .tooltip_text(format!("What's this? ({})", term.title()))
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

    let intro = gtk::Label::builder()
        .label(
            "Plain-English explanations for the storage terms Gigamap uses, plus technical notes \
             for power users.",
        )
        .xalign(0.0)
        .wrap(true)
        .build();
    intro.add_css_class("dim-label");
    list_box.append(&intro);

    let group = adw::PreferencesGroup::new();
    for &term in Term::ALL {
        let mut subtitle = term.summary().to_string();
        if let Some(d) = term.detail() {
            subtitle.push_str("\n\nDetails: ");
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
        .title("What Do These Terms Mean?")
        .content_width(600)
        .content_height(640)
        .child(&tv)
        .build();
    dialog.present(Some(parent));
}
