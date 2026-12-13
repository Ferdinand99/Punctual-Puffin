//! What makes this build Punctual Puffin as far as vole-kit is concerned:
//! names, cookies, token prefixes, migrations, translations, the settings tabs
//! and what the shared layouts show. (`webhook` and `docs` are fields the kit
//! requires; Puffin switches API tokens and the API reference off and has its
//! own webhook keys.)

use rust_embed::Embed;
use vole_kit::config::{KitConfig, KitFeatures};
use vole_kit::docs::{DocsSpec, RouteDoc};
use vole_kit::http::assets::StaticFile;
use vole_kit::notify::webhook::Wording;
use vole_kit::page::{NavItem, SettingsTab, Shell, Sidebar, SidebarItem, SidebarSection, Ui};
use vole_kit::settings::GeneralSettings;

/// The product's version (`CARGO_PKG_VERSION`).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// The product's name.
pub const NAME: &str = "Punctual Puffin";
/// `User-Agent` of outgoing requests.
pub const USER_AGENT: &str = concat!("PunctualPuffin/", env!("CARGO_PKG_VERSION"));
/// Name of the signed session cookie.
pub const SESSION_COOKIE: &str = "pf_session";
/// Prefix of API tokens (the kit's API tokens are off; the prefix is still a
/// required part of the configuration).
pub const TOKEN_PREFIX: &str = "pf_";
/// Prefix of webhook keys.
pub const HOOK_KEY_PREFIX: &str = "pfh_";
/// The database file in the data directory.
pub const DB_FILE: &str = "puffin.sqlite";

/// Puffin's own static files: icons, the web app manifest and `puffin.css`.
/// The design system (stylesheet, scripts, icon sprite, fonts) is the kit's.
#[derive(Embed)]
#[folder = "static/"]
struct StaticAssets;

/// Looks up one of Puffin's static files (for the kit's `/static/` handler).
pub fn static_file(path: &str) -> Option<StaticFile> {
    let file = StaticAssets::get(path)?;
    Some(StaticFile {
        sha256: file.metadata.sha256_hash(),
        data: file.data,
    })
}

const ERROR_EXAMPLE: &str = r#"{"error": {"code": "not_found", "message": "Not found."}}"#;

fn curl_param(_: &RouteDoc, _: &str) -> Option<String> {
    None
}

fn intro(out: &mut String, _base: &str) {
    out.push_str("# Punctual Puffin\n\nPuffin has no public API.\n\n");
}

fn nothing(_: &mut String) {}

/// The API reference is switched off ([`KitFeatures::api_docs`]); the kit
/// still wants a specification, so this one lists no routes.
pub static DOCS: DocsSpec = DocsSpec {
    routes: &[],
    openapi_title: "Punctual Puffin",
    openapi_description: "Punctual Puffin has no public API.",
    bearer_description: "API token (pf_…)",
    credentials: &[],
    error_example: ERROR_EXAMPLE,
    error_codes: &[],
    config_document: None,
    curl_path_param: curl_param,
    markdown_intro: intro,
    markdown_middle: nothing,
    markdown_outro: nothing,
    page_subtitle: "tokens.sub",
    openapi_path: "/api/v1/openapi.json",
    api_base: "/api/v1",
    example_path: "/api/v1/openapi.json",
    metrics_path: None,
    fallback_host: Some("localhost:3020"),
    param_types: &[],
    strict_access: true,
};

pub static KIT: KitConfig = KitConfig {
    product: NAME,
    slug: "punctual-puffin",
    short_name: "Puffin",
    session_cookie: SESSION_COOKIE,
    pending_2fa_cookie: "pf_2fa",
    token_prefix: TOKEN_PREFIX,
    other_token_prefixes: &[],
    version: VERSION,
    user_agent: USER_AGENT,
    backup_prefix: "puffin-before-",
    flash_cookie: "pf_flash",
    env_prefix: "PUFFIN",
    // The webhooks authenticate with their own keys, not with cookies.
    csrf_exempt_prefixes: &["/api/hooks"],
    csrf_exempt_path: no_exempt_path,
    extra_common_passwords: &["punctualpuffin", "puffin1234"],
    migrations: &crate::db::MIGRATIONS,
    embeddable_prefixes: &[],
    static_file,
    machine_path_prefixes: &["/static/", "/api/"],
    machine_paths: &["/healthz", "/healthz/ticker"],
    browser_language_prefixes: &[],
    docs: &DOCS,
    locales: &[
        ("en", include_str!("../locales/en.toml")),
        ("nb", include_str!("../locales/nb.toml")),
    ],
    ui: &Ui {
        logo: "/static/favicon.svg",
        favicon: "/static/favicon.svg",
        apple_touch_icon: "/static/apple-touch-icon.png",
        manifest: "/static/site.webmanifest",
        // The top bar's list (the kit's default frame); Puffin uses the side
        // menu ([`SIDEBAR`]), which lists the same pages in sections.
        nav: &[
            TODAY, ENTRIES, CALENDAR, ABSENCES, ZONES, TIMESHEET, REPORTS, REVIEW, SETTINGS,
        ],
        settings_tabs: &[
            SettingsTab::GENERAL,
            crate::admin::TAB,
            crate::import::pages::TAB,
            crate::me::TAB,
            crate::projects::TAB,
            crate::clients::TAB,
            crate::tags::TAB,
            crate::hooks::TAB,
            SettingsTab::USERS,
            SettingsTab::SECURITY,
        ],
        home_url: "https://hedgerow.tools/Punctual-Puffin/",
    },
    // Set on the General page; `PUFFIN_PUBLIC_URL` stores it at start-up.
    public_url_setting: Some("Settings → General"),
    webhook: Wording {
        subject: "subject",
        duration: "duration",
        url_example: "https://example.com/hooks/puffin…",
    },
    token_scopes: &[],
    // Site name, public URL, time zone and language.
    general: Some(&GeneralSettings::CORE_ONLY),
    // The signed-in footer links the running version to its release notes.
    releases_url: Some("https://github.com/Ferdinand99/Punctual-Puffin/releases/tag/v{version}"),
    // The admin role is the organisation's administrator; everyone else keeps
    // their own time. No API tokens or API reference (the webhooks have their
    // own keys), and no invitations (the Users page adds people).
    features: &KitFeatures {
        api_tokens: false,
        api_docs: false,
        shell: Shell::Sidebar(&SIDEBAR),
        ..KitFeatures::DEFAULT
    },
};

/// Today (`/`): the timer, quick start and the day's entries.
pub const TODAY: NavItem = NavItem {
    id: "today",
    href: "/",
    label: "today.title",
    short_label: "today.title",
    icon: "clock",
};
/// The week's entries (`/entries`).
pub const ENTRIES: NavItem = NavItem {
    id: "entries",
    href: "/entries",
    label: "entries.title",
    short_label: "entries.short",
    icon: "queue",
};
/// The week as a grid and the month (`/calendar`).
pub const CALENDAR: NavItem = NavItem {
    id: "calendar",
    href: "/calendar",
    label: "calendar.title",
    short_label: "calendar.short",
    icon: "calendar",
};
/// Absence and the vacation balance (`/absences`).
pub const ABSENCES: NavItem = NavItem {
    id: "absences",
    href: "/absences",
    label: "absences.title",
    short_label: "absences.short",
    icon: "sun",
};
/// The timesheet for a period and its Word file (`/timesheet`).
pub const TIMESHEET: NavItem = NavItem {
    id: "timesheet",
    href: "/timesheet",
    label: "timesheet.title",
    short_label: "timesheet.short",
    icon: "download",
};
/// Hours grouped and filtered, with files (`/reports`).
pub const REPORTS: NavItem = NavItem {
    id: "reports",
    href: "/reports",
    label: "reports.title",
    short_label: "reports.short",
    icon: "chart-bar",
};
/// The person's zones (`/zones`) and their Home Assistant recipes.
pub const ZONES: NavItem = NavItem {
    id: "zones",
    href: "/zones",
    label: "zones.title",
    short_label: "zones.short",
    icon: "globe",
};
/// What needs a look (`/review`); the side menu shows how many
/// (`static/puffin-shell.js`, from `/review/count`).
pub const REVIEW: NavItem = NavItem {
    id: "review",
    href: "/review",
    label: "review.title",
    short_label: "review.short",
    icon: "alert-circle",
};
/// The settings (`/settings`), in the top bar only: the side menu lists the
/// settings pages themselves.
pub const SETTINGS: NavItem = NavItem {
    id: "settings",
    href: "/settings",
    label: "nav.settings",
    short_label: "nav.settings",
    icon: "gear",
};

/// The kit's user management (`/settings/users`). The side menu uses the
/// kit's own name for it ("Users"), the title of the page it opens.
pub const PEOPLE_TAB: SettingsTab = SettingsTab::USERS;

/// The side menu, in the layout of the Hedgerow web vault: Puffin's pages,
/// the person's own settings, and for administrators the organisation's.
///
/// An entry for administrators must be a settings tab with
/// [`TabAccess::Admins`](vole_kit::page::TabAccess::Admins), and one for the
/// administrators of an organisation with
/// [`TabAccess::Editors`](vole_kit::page::TabAccess::Editors) (they can be
/// editors): the kit shows a plain navigation entry to everybody and hides a
/// tab from a user who may not see it. The menu hides; each page still checks
/// the role itself.
pub static SIDEBAR: Sidebar = Sidebar {
    switcher: None,
    sections: &[
        SidebarSection {
            heading: None,
            items: &[
                SidebarItem::Nav(&TODAY),
                SidebarItem::Nav(&ENTRIES),
                SidebarItem::Nav(&CALENDAR),
                SidebarItem::Nav(&ABSENCES),
                SidebarItem::Nav(&ZONES),
                SidebarItem::Nav(&TIMESHEET),
                SidebarItem::Nav(&REPORTS),
                SidebarItem::Nav(&REVIEW),
                SidebarItem::Tab(&crate::projects::TAB),
                SidebarItem::Tab(&crate::clients::TAB),
                SidebarItem::Tab(&crate::tags::TAB),
            ],
        },
        SidebarSection {
            heading: Some("nav.settings"),
            items: &[
                SidebarItem::Tab(&crate::me::TAB),
                SidebarItem::Tab(&crate::hooks::TAB),
                SidebarItem::Tab(&SettingsTab::SECURITY),
            ],
        },
        SidebarSection {
            heading: Some("shell.manage"),
            items: &[
                SidebarItem::Tab(&PEOPLE_TAB),
                SidebarItem::Tab(&crate::admin::TAB),
                SidebarItem::Tab(&crate::import::pages::TAB),
                SidebarItem::Tab(&SettingsTab::GENERAL),
            ],
        },
    ],
    home: "/",
};

/// Every exempt path is a prefix above.
fn no_exempt_path(_: &str) -> bool {
    false
}

/// Installs [`KIT`]. Call it first thing at start-up, and in test set-up.
pub fn install() {
    vole_kit::config::install(&KIT);
}
