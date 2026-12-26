//! The default firewall rules: a list of paths that bots probe for secrets (`.env`, `.git`, keys,
//! backups, debug pages) and that no visitor of a working site asks for. The routers deny them for
//! a project that has them on, after the install's firewall and the project's own IP blocks and
//! custom rules (as Vercel runs its managed rulesets after custom rules), so a project's own bypass
//! rule skips them too (the router's `default_rules.rs`).
//!
//! A project has them on from its first deployment (`ProjectRouting::default_rules`, set by
//! publish.rs); a project from before them has them off until someone turns them on, so an upgrade
//! never blocks a path that answered yesterday. Each rule is on or off by default
//! ([`DefaultRule::on`]); a project's members turn any of them off, or an opt-in one on, from the
//! dashboard's Firewall → Rule Settings or `forkrail firewall defaults`, and that applies at once
//! ([`DefaultRules`]). A project that never changed one follows this list as it is, rules added
//! later included.
//!
//! The rules are written as Vercel firewall rules (one `path` condition with `re`, action `deny`),
//! so the public list (forkrail.com/docs/default-firewall-rules) and the dashboard
//! (`src/lib/default-rules.json`, a copy of `default-rules.json` here) can show each one as a
//! custom rule anyone can copy. The path they look at is the request's, percent-decoded, with empty
//! segments dropped (`firewall::normalize_path`), and matching ignores case.
//!
//! What's left out, and why ("if you think these might block good users then don't add these"):
//! any rule a real site might need answered. Source maps (error trackers fetch them),
//! `llms.txt`/`AGENTS.md`, `docker-compose.yml` and public keys (`id_rsa.pub`, `.pem`
//! certificates) that sites offer for download, `/server-status` (a real page on many sites), dumps
//! of open data (`database.zip`, `world.sql`) and every dotfile in general (a `.net-tips` post, a
//! code browser's `.github` folder). PHP, WordPress, framework consoles and app config files are
//! opt-in ([`DefaultRule::on`] false): sites moved from WordPress or PHP still answer their old
//! links, and a headless WordPress serves `/wp-content/uploads`.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// One default rule.
#[derive(Debug)]
pub struct DefaultRule {
    /// Its id; the routers' log lines name it as `default_<id>` ([`log_id`]).
    pub id: &'static str,
    pub name: &'static str,
    /// What it blocks, in a sentence, as the dashboard and the public list say it.
    pub about: &'static str,
    /// Paths it blocks, as bots send them.
    pub examples: &'static [&'static str],
    /// Whether it's on for a project that didn't change it.
    pub on: bool,
    /// The regular expression on the request's path.
    pub pattern: &'static str,
}

/// The log id's prefix: a default rule's verdict names `default_<id>`, a custom rule's `rule_…`.
pub const LOG_PREFIX: &str = "default_";

/// The list, in the order the routers check it and the dashboard shows it.
pub const DEFAULT_RULES: &[DefaultRule] = &[
    DefaultRule {
        id: "version_control",
        name: "Version control folders",
        about: "Git, Subversion, Mercurial and Bazaar folders, which hold your source code and its history.",
        examples: &["/.git/config", "/.git/HEAD", "/app/.git/index", "/.svn/entries", "/.hg/store/00manifest.i"],
        on: true,
        pattern: r"(^|/)\.(git|svn|hg|bzr)(/|$)",
    },
    DefaultRule {
        id: "env_files",
        name: "Environment files",
        about: ".env files and their copies, which hold API keys and database passwords.",
        examples: &["/.env", "/.env.local", "/.env.production", "/api/.env", "/.env.bak", "/.env.example", "/.envrc"],
        on: true,
        pattern: r"(^|/)\.env([._-][^/]*)?$|(^|/)\.envrc$",
    },
    DefaultRule {
        id: "credentials",
        name: "Keys and credentials",
        about: "Private keys, credential folders and the files that tools keep passwords and tokens in.",
        examples: &[
            "/.ssh/id_rsa",
            "/id_ed25519",
            "/.git-credentials",
            "/.npmrc",
            "/privkey.pem",
            "/.docker/config.json",
            "/.vscode/sftp.json",
            "/credentials.json",
            "/serviceAccountKey.json",
            "/secrets.yml",
            "/terraform.tfstate",
            "/.aws/credentials",
        ],
        on: true,
        pattern: concat!(
            r"(^|/)\.(aws|ssh|gnupg|kube|docker|azure)(/|$)",
            r"|(^|/)\.config/gcloud(/|$)",
            r"|(^|/)\.(npmrc|yarnrc|yarnrc\.yml|pypirc|netrc|pgpass|my\.cnf|git-credentials|htpasswd|boto|s3cfg|dockercfg|ftpconfig)$",
            r"|(^|/)\.vscode/sftp\.json$|(^|/)sftp-config\.json$",
            r"|(^|/)id_(rsa|dsa|ecdsa|ed25519)$|\.ppk$",
            r"|(^|/)(privkey|private[-_]?key|private|server)\.key$|(^|/)(privkey|private[-_]?key|private)\.pem$",
            r"|(^|/)(credentials|secrets?|service[-_]?account[^/]*|serviceaccountkey|firebase-adminsdk[^/]*|application_default_credentials|client_secrets?[^/]*|gcp-credentials|google-credentials)\.json$",
            r"|(^|/)secrets?\.ya?ml$",
            r"|\.tfstate(\.backup)?$|(^|/)terraform\.tfvars(\.json)?$",
        ),
    },
    DefaultRule {
        id: "server_config",
        name: "Server config files",
        about: "WordPress's wp-config.php and its copies, web server config files, and the files that list a folder's contents.",
        examples: &["/wp-config.php", "/wp-config.php.bak", "/blog/wp-config.txt", "/web.config", "/.htaccess", "/.DS_Store", "/.idea/workspace.xml"],
        on: true,
        pattern: r"(^|/)wp-config\.[^/]*$|(^|/)(web\.config|\.htaccess|\.ds_store)$|(^|/)\.idea/(workspace|datasources|datasources\.local|webservers|deployment)\.xml$",
    },
    DefaultRule {
        id: "backup_copies",
        name: "Backup copies of code",
        about: "Copies that editors and people leave next to code and config files, which a server sends as plain text.",
        examples: &["/index.php.bak", "/config.php.old", "/settings.py.orig", "/.index.php.swp", "/app.js~", "/config.bak"],
        on: true,
        pattern: concat!(
            r"\.(php\d?|phtml|inc|asp|aspx|jsp|cgi|pl|py|rb|js|cjs|mjs|ts|json|ya?ml|toml|xml|ini|conf|cfg|config|env|sql|sh|properties)(\.(bak|old|orig|save|swp|swo|backup|bkp|tmp|copy)|~)$",
            r"|(^|/)(config|configuration|settings|database|db|web|app|application|local)\.(bak|old|orig|backup|bkp)$",
        ),
    },
    DefaultRule {
        id: "backup_archives",
        name: "Site and database backups",
        about: "Archives and database dumps under the names that backup tools and hosting panels give them.",
        examples: &["/backup.zip", "/backup.tar.gz", "/wwwroot.rar", "/public_html.zip", "/dump.sql", "/db.sql.gz"],
        on: true,
        pattern: concat!(
            r"(^|/)(backups?|site[-_]?backup|full[-_]?backup|db[-_]?backup|database[-_]?backup|wwwroot|htdocs|httpdocs|public_html)\.(zip|rar|7z|tar|tgz|gz|bz2|xz|tar\.gz|tar\.bz2|tar\.xz|sql|sql\.gz|sql\.zip|bak)$",
            r"|(^|/)(dump|db|database|mysql)\.sql(\.gz|\.zip|\.bz2|\.xz)?$",
        ),
    },
    DefaultRule {
        id: "debug_pages",
        name: "Debug pages and logs",
        about: "Pages and logs that print a server's settings, environment or errors, and the endpoints that known exploits call.",
        examples: &[
            "/phpinfo.php",
            "/_profiler/phpinfo",
            "/_ignition/execute-solution",
            "/vendor/phpunit/phpunit/src/Util/PHP/eval-stdin.php",
            "/actuator/env",
            "/actuator/heapdump",
            "/debug.log",
            "/storage/logs/laravel.log",
        ],
        on: true,
        pattern: concat!(
            r"(^|/)(phpinfo|php[-_]info)(\.php)?$|(^|/)_profiler/phpinfo|(^|/)_ignition/|(^|/)_debugbar/|eval-stdin\.php$",
            r"|(^|/)actuator/(env|heapdump|threaddump|configprops|jolokia|logfile|shutdown|httptrace|httpexchanges|trace|beans|mappings|gateway)(/|$)",
            r"|(^|/)(error_log|error\.log|debug\.log|laravel\.log|php_errors\.log|npm-debug\.log|yarn-error\.log|access\.log|access_log)$",
        ),
    },
    DefaultRule {
        id: "path_traversal",
        name: "Path traversal",
        about: "Paths that climb out of the site's folder with ../, sent plain or encoded, to reach files such as /etc/passwd.",
        examples: &["/../../etc/passwd", "/static/..%2f..%2fetc/passwd", "/%252e%252e/etc/passwd", "/..;/admin", "/images/..\\..\\windows/win.ini"],
        on: true,
        // After one decoding: `..` as a whole segment, or a dot still encoded (sent twice encoded).
        pattern: r"(^|/|\\)\.\.(/|\\|;|$)|%2e(%2e|\.)|\.%2e",
    },
    DefaultRule {
        id: "metadata_probes",
        name: "Server metadata paths",
        about: "Paths of the metadata service that cloud servers answer inside, which bots try in case an app passes requests on to it.",
        examples: &["/latest/meta-data/", "/latest/user-data", "/latest/api/token", "/computeMetadata/v1/", "/metadata/instance"],
        on: true,
        pattern: r"^/latest/(meta-data|user-data|api/token)(/|$)|^/computemetadata/v1(/|$)|^/metadata/(instance|identity/oauth2)(/|$)",
    },
    DefaultRule {
        id: "script_files",
        name: "PHP, ASP, JSP and CGI scripts",
        about: "Any .php, .asp, .aspx, .jsp or .cgi path, and /cgi-bin. Turn it on when your app answers none of these, old links included.",
        examples: &["/index.php", "/admin/login.php", "/default.aspx", "/login.jsp", "/cgi-bin/test.cgi"],
        on: false,
        pattern: r"\.(php\d?|phtml|phar|asp|aspx|ashx|asmx|axd|jsp|jspx|cgi)$|\.php\d?/|^/cgi-bin(/|$)",
    },
    DefaultRule {
        id: "wordpress_paths",
        name: "WordPress and database admin paths",
        about: "WordPress's folders and login, and database admin tools. Turn it on when your app isn't WordPress and keeps no WordPress links.",
        examples: &["/wp-admin/", "/wp-login.php", "/wp-content/plugins/x/readme.txt", "/xmlrpc.php", "/phpmyadmin/", "/adminer.php"],
        on: false,
        pattern: concat!(
            r"(^|/)(wp-admin|wp-content|wp-includes|wp-json|wordpress)(/|$)",
            r"|(^|/)(wp-login|xmlrpc|wp-cron|wp-signup|wp-trackback)\.php$",
            r"|(^|/)(phpmyadmin|pma|myadmin|mysqladmin|adminer|dbadmin)(/|\.php|$)",
        ),
    },
    DefaultRule {
        id: "framework_consoles",
        name: "Framework consoles",
        about: "Spring Boot's /actuator, Laravel's Telescope and Horizon, Symfony's profiler, Tomcat's manager and Jolokia.",
        examples: &["/actuator", "/actuator/health", "/telescope/requests", "/horizon/api/stats", "/_profiler/latest", "/manager/html", "/jolokia/list"],
        on: false,
        pattern: r"(^|/)(actuator|telescope|horizon|_profiler|jolokia)(/|$)|(^|/)manager/html(/|$)",
    },
    DefaultRule {
        id: "app_files",
        name: "App config and lock files",
        about: "Server frameworks' config files and package managers' lock files. Turn it on for an API that serves no files.",
        examples: &["/application.yml", "/config/database.yml", "/settings.py", "/appsettings.json", "/composer.lock", "/package-lock.json"],
        on: false,
        pattern: concat!(
            r"(^|/)(application|bootstrap)(-[a-z0-9]+)?\.(ya?ml|properties)$|(^|/)(parameters|database)\.ya?ml$|(^|/)(local_)?settings\.py$|(^|/)appsettings[^/]*\.json$",
            r"|(^|/)(composer\.(json|lock)|package-lock\.json|yarn\.lock|pnpm-lock\.yaml|gemfile(\.lock)?|pipfile(\.lock)?|poetry\.lock|requirements\.txt|go\.sum|cargo\.lock)$",
        ),
    },
];

/// A rule by its id.
pub fn rule(id: &str) -> Option<&'static DefaultRule> {
    DEFAULT_RULES.iter().find(|r| r.id == id)
}

/// The id a verdict of rule `id` carries in the logs.
pub fn log_id(id: &str) -> String {
    format!("{LOG_PREFIX}{id}")
}

/// A project's own choices: the rules on by default it turned off, and the opt-in ones it turned
/// on. Ids no longer on the list are kept and ignored, so a table written before a rule went away
/// still reads. `disabled`: someone turned the default rules off for the project; none run, and
/// its choices wait for them to be turned on again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultRules {
    #[serde(default, skip_serializing_if = "is_false")]
    pub disabled: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub off: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub on: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_at: Option<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Ids a project's choices may hold, and an id's length.
const MAX_CHOICES: usize = 64;
const MAX_ID: usize = 64;

impl DefaultRules {
    /// Whether `rule` runs for the project.
    pub fn is_on(&self, rule: &DefaultRule) -> bool {
        if rule.on { !self.off.contains(rule.id) } else { self.on.contains(rule.id) }
    }

    /// Turn rule `id` on or off for the project; the rule.
    pub fn set(&mut self, id: &str, on: bool) -> Result<&'static DefaultRule, String> {
        let rule = rule(id).ok_or_else(|| format!("there's no default rule {id:?}"))?;
        // Kept only where the project differs from the list: a rule left as it comes follows it.
        self.off.remove(id);
        self.on.remove(id);
        match (rule.on, on) {
            (true, false) => {
                self.off.insert(id.to_owned());
            }
            (false, true) => {
                self.on.insert(id.to_owned());
            }
            _ => {}
        }
        Ok(rule)
    }

    /// Whether every rule is as it comes (who changed them last aside).
    pub fn is_default(&self) -> bool {
        DEFAULT_RULES.iter().all(|r| self.is_on(r) == r.on)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.off.len() + self.on.len() > MAX_CHOICES {
            return Err(format!("default_rules: at most {MAX_CHOICES} changes"));
        }
        if self.off.iter().chain(&self.on).any(|id| id.is_empty() || id.len() > MAX_ID) {
            return Err("default_rules: an id is empty or too long".to_owned());
        }
        Ok(())
    }
}

/// The ids of the rules that run for a project with these choices (none: the list's own).
pub fn in_force(choices: Option<&DefaultRules>) -> Vec<&'static str> {
    let none = DefaultRules::default();
    let choices = choices.unwrap_or(&none);
    DEFAULT_RULES.iter().filter(|r| choices.is_on(r)).map(|r| r.id).collect()
}

/// The ids of the rules that run for a project whose routing has `choices`
/// (`ProjectRouting::default_rules`): none where it has none, a project from before them that
/// nobody turned them on for, nor where they were turned off; else the list with its changes.
pub fn of_project(choices: Option<&DefaultRules>) -> Vec<&'static str> {
    match choices {
        Some(c) if !c.disabled => in_force(Some(c)),
        _ => Vec::new(),
    }
}

/// A default rule as a Vercel firewall rule: how the routers run it, and how the public list shows it.
#[cfg(feature = "rules")]
pub fn as_rule(rule: &DefaultRule) -> crate::firewall::Rule {
    use crate::firewall::{Action, Condition, Group, Mitigate, Rule, RuleAction, Value};
    Rule {
        id: log_id(rule.id),
        name: rule.name.to_owned(),
        description: rule.about.to_owned(),
        active: true,
        condition_group: vec![Group { conditions: vec![Condition { kind: "path".to_owned(), op: "re".to_owned(), neg: false, key: None, value: Some(Value::Text(rule.pattern.to_owned())) }] }],
        action: RuleAction { mitigate: Mitigate { action: Action::Deny, redirect: None, action_duration: None, bypass_system: None, rate_limit: None } },
        group: None,
        unknown: Default::default(),
    }
}

/// The configuration of the rules `ids`, in the list's order: what the routers compile for a project.
#[cfg(feature = "rules")]
pub fn config(ids: &[&str]) -> crate::firewall::Config {
    crate::firewall::Config { rules: DEFAULT_RULES.iter().filter(|r| ids.contains(&r.id)).map(as_rule).collect(), ..Default::default() }
}

#[cfg(all(test, feature = "rules"))]
mod tests {
    use super::*;
    use crate::firewall::{Decision, Firewall, NoLimits, Request};

    fn request<'a>(raw_path: &'a str, headers: &'a http::HeaderMap) -> Request<'a> {
        Request {
            method: "GET",
            host: "app.example.com",
            raw_path,
            target_path: None,
            query: None,
            headers,
            ip: "192.0.2.1".parse().unwrap(),
            protocol: "HTTP/1.1",
            scheme: "https",
            environment: "production",
            region: "us-east-1",
            continent: None,
            country: None,
            country_region: None,
            city: None,
            asn: None,
            ja4: None,
            rate_limit_api: None,
            challenge_passed: false,
        }
    }

    /// The rule that denies `path` under `firewall`, by its list id.
    fn denied_by(firewall: &Firewall, path: &str) -> Option<String> {
        let headers = http::HeaderMap::new();
        let v = firewall.check(&request(path, &headers), &NoLimits);
        match v.decision {
            Decision::Deny { persist: None } => Some(v.rule.unwrap().trim_start_matches(LOG_PREFIX).to_owned()),
            Decision::Allow => None,
            other => panic!("{path}: a default rule only denies, not {other:?}"),
        }
    }

    fn all() -> Firewall {
        Firewall::new(&config(&DEFAULT_RULES.iter().map(|r| r.id).collect::<Vec<_>>())).unwrap()
    }

    fn defaults() -> Firewall {
        Firewall::new(&config(&in_force(None))).unwrap()
    }

    #[test]
    fn every_example_is_denied_by_its_own_rule() {
        let all = all();
        for rule in DEFAULT_RULES {
            assert!(!rule.examples.is_empty(), "{}: give examples", rule.id);
            let alone = Firewall::new(&config(&[rule.id])).unwrap();
            for path in rule.examples {
                assert_eq!(denied_by(&alone, path).as_deref(), Some(rule.id), "{path} should be denied by {}", rule.id);
                assert!(denied_by(&all, path).is_some(), "{path}");
                // Case doesn't get past it.
                assert!(denied_by(&alone, &path.to_ascii_uppercase()).is_some(), "{path} in capitals");
            }
        }
    }

    /// Paths that real visitors, browsers, crawlers and frameworks ask for: none of the rules on
    /// by default may deny one.
    const GOOD: &[&str] = &[
        "/",
        "/index.html",
        "/about",
        "/blog/hello-world",
        "/blog/how-to-use-dotenv",
        "/blog/.net-tips",
        "/blog/see-you~",
        "/~alice/notes",
        "/.well-known/acme-challenge/abc123",
        "/.well-known/security.txt",
        "/.well-known/apple-app-site-association",
        "/.well-known/forkrail/rate-limit-api/rl_1",
        "/.well-known/vercel/flags",
        "/_next/static/chunks/main-abc123.js",
        "/_next/image",
        "/_next/data/build-1/index.json",
        "/_vercel/insights/script.js",
        "/_astro/index.abc.css",
        "/_app/immutable/start.js",
        "/_nuxt/entry.js",
        "/assets/index-abc.js",
        "/assets/index-abc.js.map",
        "/api/users/123",
        "/api/env",
        "/api/config",
        "/env.js",
        "/config.json",
        "/config.js",
        "/manifest.json",
        "/package.json",
        "/robots.txt",
        "/sitemap.xml",
        "/llms.txt",
        "/AGENTS.md",
        "/CLAUDE.md",
        "/favicon.ico",
        "/docs/env-variables",
        "/docs/configuration",
        "/owner/repo/blob/main/.github/workflows/ci.yml",
        "/owner/repo/blob/main/.gitignore",
        "/owner/repo/blob/main/.gitattributes",
        "/owner/repo/blob/main/.vscode/settings.json",
        "/owner/repo.git/info/refs",
        "/downloads/docker-compose.yml",
        "/docker-compose.yml",
        "/keys/id_ed25519.pub",
        "/id_rsa.pub",
        "/certs/ca.pem",
        "/cert.pem",
        "/slides/talk.key",
        "/games/slot1.save",
        "/data/database.zip",
        "/data/world.sql",
        "/AdventureWorks.bak",
        "/server-status",
        "/status",
        "/actuator/health",
        "/horizon",
        "/telescope/buy",
        "/old/about.php",
        "/default.aspx",
        "/wp-content/uploads/2019/01/photo.jpg",
        "/wp-json/wp/v2/posts",
        "/latest",
        "/latest/news",
        "/latest/dynamic",
        "/metadata",
        "/metadata/tags",
        "/products/env-sensor",
        "/files/my..notes.txt",
        "/wait...",
        "/...",
        "/a/b./c",
        "/search/50%25-off",
        "/videos/segment1.ts",
        "/settings",
        "/account/credentials",
        "/api/secrets",
        "/backup",
        "/backups/2024",
        "/backup.html",
        "/changelog",
        "/logs",
        "/blog/error-log-tips",
        "/settings.py.html",
        "/application.yml",
        "/composer.json",
        "/package-lock.json",
        "/phpmyadmin-alternatives",
    ];

    #[test]
    fn no_rule_on_by_default_denies_a_real_visitors_path() {
        let defaults = defaults();
        for path in GOOD {
            assert_eq!(denied_by(&defaults, path), None, "{path} must pass the rules on by default");
        }
    }

    #[test]
    fn opt_in_rules_stay_off_until_a_project_turns_them_on() {
        let defaults = defaults();
        assert_eq!(denied_by(&defaults, "/index.php"), None);
        assert_eq!(denied_by(&defaults, "/wp-admin/"), None);
        let mut choices = DefaultRules::default();
        choices.set("script_files", true).unwrap();
        choices.set("env_files", false).unwrap();
        assert_eq!((choices.on.len(), choices.off.len()), (1, 1));
        let mine = Firewall::new(&config(&in_force(Some(&choices)))).unwrap();
        assert_eq!(denied_by(&mine, "/index.php").as_deref(), Some("script_files"));
        assert_eq!(denied_by(&mine, "/.env"), None, "turned off");
        assert_eq!(denied_by(&mine, "/.git/config").as_deref(), Some("version_control"), "the rest as they come");
        // Back as they come: nothing kept.
        choices.set("script_files", false).unwrap();
        choices.set("env_files", true).unwrap();
        assert!(choices.on.is_empty() && choices.off.is_empty() && choices.is_default());
        assert!(choices.set("nope", true).is_err());
    }

    #[test]
    fn a_project_from_before_them_has_none_until_they_are_turned_on() {
        assert!(of_project(None).is_empty(), "nothing a project from before them answered changes");
        let on = of_project(Some(&DefaultRules::default()));
        assert_eq!(on, in_force(None));
        assert!(on.contains(&"env_files") && !on.contains(&"script_files"));
        let mut choices = DefaultRules::default();
        choices.set("env_files", false).unwrap();
        assert!(!of_project(Some(&choices)).contains(&"env_files"));
        // Turned off: none run, and the choices are kept for when they're on again.
        choices.disabled = true;
        assert!(of_project(Some(&choices)).is_empty());
        let json = serde_json::to_value(&choices).unwrap();
        assert_eq!(json["disabled"], true);
        let back: DefaultRules = serde_json::from_value(json).unwrap();
        assert!(back.off.contains("env_files"));
        assert!(serde_json::to_value(DefaultRules::default()).unwrap().get("disabled").is_none(), "left out when false");
    }

    #[test]
    fn ids_are_unique_and_the_list_reads_as_vercel_rules() {
        let mut seen = BTreeSet::new();
        for rule in DEFAULT_RULES {
            assert!(seen.insert(rule.id), "{} twice", rule.id);
            assert!(rule.id.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'), "{}", rule.id);
            assert!(rule.name.len() <= crate::firewall::MAX_NAME && rule.about.len() <= crate::firewall::MAX_DESCRIPTION, "{}", rule.id);
        }
        let json = serde_json::to_value(config(&in_force(None))).unwrap();
        let back: crate::firewall::Config = serde_json::from_value(json).unwrap();
        assert_eq!(back.rules.len(), DEFAULT_RULES.iter().filter(|r| r.on).count());
        assert!(back.rules.iter().all(|r| r.id.starts_with(LOG_PREFIX)));
        // Unknown ids from an older list are kept and ignored.
        let old: DefaultRules = serde_json::from_value(serde_json::json!({"off": ["gone_rule", "env_files"]})).unwrap();
        old.validate().unwrap();
        assert!(!in_force(Some(&old)).contains(&"env_files"));
    }

    /// The list as JSON: the public list and the dashboard's names (forkrail-web
    /// `src/lib/default-rules.json`) are a copy of this file. After changing the list, run this
    /// test with `FORKRAIL_WRITE_DEFAULT_RULES=1` and copy the file over.
    #[test]
    fn the_published_list_is_this_list() {
        let list: Vec<serde_json::Value> = DEFAULT_RULES
            .iter()
            .map(|r| serde_json::json!({"id": r.id, "log_id": log_id(r.id), "name": r.name, "about": r.about, "examples": r.examples, "on": r.on, "pattern": r.pattern}))
            .collect();
        let json = serde_json::to_string_pretty(&list).unwrap() + "\n";
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/src/default-rules.json");
        if std::env::var_os("FORKRAIL_WRITE_DEFAULT_RULES").is_some() {
            std::fs::write(path, &json).unwrap();
        }
        assert_eq!(std::fs::read_to_string(path).unwrap_or_default(), json, "the list changed: write default-rules.json again (see above)");
    }
}
