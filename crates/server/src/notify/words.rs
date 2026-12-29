//! What people are told of an event, in the bell and by email: `deploy/notify/lib.mjs` in the same
//! words, for the kinds that a server has.

use serde_json::Value;

/// The events that people are told of: the kind of notification each makes, which they can turn
/// off, and whether only owners get it, or first whoever made the deployment.
pub const NOTIFIED: [(&str, &str, bool); 8] = [
    ("deployment.error", "deployment_failed", false),
    ("domain.certificate.renew.failed", "certificate_failed", true),
    ("attack.detected", "attack_detected", true),
    (DISK_LOW, "server_full", true),
    (APP_DISK_LOW, "app_disk_full", true),
    (BACKUP_FAILED, "backup_failed", true),
    (APP_BUSY, "app_busy", true),
    (OVERFLOW_FAILED, "overflow_failed", true),
];
/// A server's own (`care.rs`).
pub const DISK_LOW: &str = "server.disk.low";
pub const APP_DISK_LOW: &str = "server.app.disk.low";
pub const BACKUP_FAILED: &str = "server.backup.failed";
/// Its router's (`overflow.rs`).
const APP_BUSY: &str = "server.app.busy";
const OVERFLOW_FAILED: &str = "server.overflow.failed";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct What {
    pub kind: &'static str,
    pub owners: bool,
    pub title: String,
    pub body: String,
    pub link: Option<String>,
    pub project: Option<String>,
}

/// The project an event is about, if it's about one.
pub fn project(event: &Value) -> Option<&str> {
    let project = &event["payload"]["project"];
    project.as_str().or(project["name"].as_str())
}

/// One line of at most `most` characters.
fn clip(text: &str, most: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() > most { text.chars().take(most - 1).chain(['…']).collect() } else { text }
}

/// What's said of `event`; `dashboard` is the dashboard's address, for links it doesn't have.
pub fn of(event: &Value, dashboard: &str) -> Option<What> {
    let (event_kind, kind, owners) = *NOTIFIED.iter().find(|(name, ..)| event["type"] == *name)?;
    let p = &event["payload"];
    let text = |v: &Value| v.as_str().map(str::to_owned);
    let page = |path: &str| (!dashboard.is_empty()).then(|| format!("{dashboard}{path}"));
    let what = |title: String, body: String, link: Option<String>| What { kind, owners, title, body, link, project: None };
    Some(match event_kind {
        "deployment.error" => {
            let d = &p["deployment"];
            let project = project(event).or(d["name"].as_str()).unwrap_or("a project").to_owned();
            let target = if p["target"] == "production" { "Production" } else { "Preview" };
            let commit = d["meta"]["githubCommitMessage"].as_str().map_or(String::new(), |m| format!(" ({})", clip(m, 80)));
            let step = d["error"]["step"].as_str().map_or(String::new(), |s| format!(" while {}", s.to_lowercase()));
            let why = d["error"]["message"].as_str().map_or(String::new(), |m| format!(": {}", clip(m, 280)));
            let body = format!("{target} deployment {}{commit} failed{step}{why}", d["id"].as_str().unwrap_or_default());
            What { project: Some(project.clone()), ..what(format!("Deployment failed: {project}"), body, text(&p["links"]["deployment"]).or(page(&format!("/projects/{project}")))) }
        }
        "domain.certificate.renew.failed" => {
            let domain = p["domain"]["name"].as_str().unwrap_or("a domain");
            let why = p["error"].as_str().map_or(String::new(), |e| format!(": {}", clip(e, 240)));
            let until = p["expires"].as_str().map_or(String::new(), |e| format!(" The current certificate keeps serving until {}.", e.get(..10).unwrap_or(e)));
            what(format!("Certificate renewal failed: {domain}"), format!("Renewing the certificate for {domain} failed{why}.{until}"), page("/domains"))
        }
        "attack.detected" => {
            let blocked = p["blocks"].as_u64().filter(|n| *n > 0).map_or(String::new(), |n| format!(", and blocked {n}"));
            let body = format!("This server refused {} requests and connections from {} addresses in the last minute{blocked}.", p["refused"].as_u64().unwrap_or(0), p["addresses"].as_u64().map_or("several".to_owned(), |n| n.to_string()));
            what("Attack detected".to_owned(), body, page("/"))
        }
        DISK_LOW => {
            let gb = |name: &str| format!("{:.1} GB", p[name].as_u64().unwrap_or(0) as f64 / 1024.0);
            let builds = if p["builds"] == false { " New deployments don't build until there's more room." } else { "" };
            let body = format!("{} of {} is left.{builds} The Usage page shows what takes the room; keeping fewer old versions of a project frees some.", gb("freeMb"), gb("totalMb"));
            what("The server's disk is nearly full".to_owned(), body, page("/usage"))
        }
        APP_DISK_LOW => {
            let project = project(event).unwrap_or("an app").to_owned();
            let (gb, free) = (p["gb"].as_u64().unwrap_or(0), p["freeMb"].as_u64().unwrap_or(0));
            let left = if free < 1024 { format!("{free} MB") } else { format!("{:.1} GB", free as f64 / 1024.0) };
            let (title, now) = match p["full"] == true {
                true => (format!("The disk of {project} is full"), format!("{project} can't save new files any more: {left} of its {gb} GB is left.")),
                false => (format!("The disk of {project} is nearly full"), format!("{left} of its {gb} GB is left. Once it's full, {project} can't save new files.")),
            };
            let next = match p["larger"].as_u64() {
                Some(larger) => format!("Make it larger in the project's settings, under Resources, for example to {larger} GB. That takes a few seconds, and its files stay."),
                None => "The server's own disk has no room to make it larger. Delete files that the app no longer needs, keep fewer old versions of your projects, or give the server a larger disk.".to_owned(),
            };
            What { project: Some(project.clone()), ..what(title, format!("{now} {next}"), page(&format!("/projects/{project}/settings?section=functions#disk"))) }
        }
        APP_BUSY => {
            let project = project(event).unwrap_or("an app").to_owned();
            let next = match p["overflow"] == true {
                true => "Its other address didn't take them either.",
                false => "More copies or a larger server help. So does another address where the app runs: the project's settings take one, and visitors go there while it's busy here.",
            };
            let body = format!("The server had no time left for some visitors of {project}, and asked them to try again in a moment. {next}");
            What { project: Some(project.clone()), ..what(format!("Too many visitors: {project}"), body, page(&format!("/projects/{project}/settings"))) }
        }
        OVERFLOW_FAILED => {
            let project = project(event).unwrap_or("an app").to_owned();
            let there = p["address"].as_str().unwrap_or("its other address");
            let why = p["why"].as_str().map_or(String::new(), |w| format!(": {}", clip(w, 240)));
            let limited = match why.contains("answered 429") {
                true => " The other host limits how much one address may ask, and all these visitors come to it from this server's address. Let that one through there, and its IPv6 address too if it has one.",
                false => "",
            };
            let body = format!("Visitors that {project} had no time for went to {there}, which couldn't answer{why}.{limited} They wait in line on this server instead, and it's tried again every 30 seconds while there are any.");
            What { project: Some(project.clone()), ..what(format!("The other address of {project} doesn't answer"), body, page(&format!("/projects/{project}/settings"))) }
        }
        _ => {
            let why = p["error"].as_str().map_or(String::new(), |e| format!(": {}", clip(e, 240)));
            what("The server's backup failed".to_owned(), format!("There's no new backup that can be relied on{why}. It's tried again by itself."), page("/settings/backups"))
        }
    })
}

impl What {
    /// Its title and text, with how many more failed since the last email.
    pub fn with_missed(&self, missed: u64) -> (String, String) {
        match missed {
            0 => (self.title.clone(), self.body.clone()),
            n => (format!("{} ({n} more since)", self.title), format!("{}. {n} more failed since the last email; each is in the dashboard's notifications.", self.body.trim_end_matches('.'))),
        }
    }
}

/// An email before it's laid out. `settings` is where its reader changes what they get.
pub struct Mail<'a> {
    pub title: &'a str,
    pub body: &'a str,
    pub link: Option<&'a str>,
    pub action: &'a str,
    pub settings: Option<&'a str>,
}

pub struct Written {
    pub subject: String,
    pub text: String,
    pub html: String,
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

impl Mail<'_> {
    pub fn write(&self) -> Written {
        let link = self.link.filter(|l| !l.is_empty());
        let footer = self.settings.map_or("Sent by forkrail.".to_owned(), |s| format!("You get this because of your notification settings: {s}"));
        let text = [self.title, "", self.body].into_iter().map(str::to_owned).chain(link.into_iter().flat_map(|l| [String::new(), format!("{}: {l}", self.action)])).chain([String::new(), "--".to_owned(), footer]).collect::<Vec<_>>().join("\n");
        let button = link.map_or(String::new(), |l| {
            format!(
                r#"<tr><td style="padding:20px 28px 8px"><a href="{}" style="display:inline-block;background:#5b5bd6;color:#ffffff;text-decoration:none;font-size:14px;font-weight:600;padding:10px 16px;border-radius:8px">{}</a></td></tr>"#,
                escape(l),
                escape(self.action)
            )
        });
        let footer = self.settings.map_or("Sent by forkrail.".to_owned(), |s| format!(r#"You get this because of your <a href="{}" style="color:#71717a">notification settings</a>."#, escape(s)));
        let html = format!(
            r#"<!doctype html><html><body style="margin:0;padding:24px;background:#f6f6f7;font-family:-apple-system,Segoe UI,Helvetica,Arial,sans-serif;color:#18181b">
<table role="presentation" width="100%" cellspacing="0" cellpadding="0" style="max-width:560px;margin:0 auto;background:#ffffff;border:1px solid #e4e4e7;border-radius:10px">
<tr><td style="padding:28px 28px 8px;font-size:13px;color:#71717a;letter-spacing:.02em">forkrail</td></tr>
<tr><td style="padding:0 28px;font-size:20px;font-weight:600;line-height:1.35">{}</td></tr>
<tr><td style="padding:12px 28px 4px;font-size:15px;line-height:1.55;color:#3f3f46">{}</td></tr>
{button}
<tr><td style="padding:20px 28px 28px;font-size:12px;line-height:1.5;color:#a1a1aa">{footer}</td></tr>
</table></body></html>"#,
            escape(self.title),
            escape(self.body)
        );
        Written { subject: self.title.to_owned(), text, html }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn each_kind_has_its_words() {
        let failed = json!({"type": "deployment.error", "payload": {
            "project": {"name": "shop"}, "target": "production", "links": {"deployment": "https://d/projects/shop/deployments/1a"},
            "deployment": {"id": "1a", "meta": {"githubCommitMessage": "Fix\nthe cart"}, "error": {"step": "Building", "message": "exit code 1"}},
        }});
        let what = of(&failed, "https://d").unwrap();
        assert_eq!((what.title.as_str(), what.body.as_str()), ("Deployment failed: shop", "Production deployment 1a (Fix the cart) failed while building: exit code 1"));
        assert_eq!((what.link.as_deref(), what.project.as_deref(), what.owners), (Some("https://d/projects/shop/deployments/1a"), Some("shop"), false));
        assert_eq!(what.with_missed(2).0, "Deployment failed: shop (2 more since)");
        let full = of(&json!({"type": DISK_LOW, "payload": {"freeMb": 3000, "totalMb": 40_000, "builds": false}}), "https://d").unwrap();
        assert!(full.body.starts_with("2.9 GB of 39.1 GB is left. New deployments don't build"), "{}", full.body);
        let disk = |full: bool, larger: Value| of(&json!({"type": APP_DISK_LOW, "payload": {"project": {"name": "shop"}, "gb": 10, "freeMb": 900, "full": full, "larger": larger}}), "https://d").unwrap();
        let nearly = disk(false, json!(20));
        assert_eq!((nearly.title.as_str(), nearly.link.as_deref(), nearly.project.as_deref()), ("The disk of shop is nearly full", Some("https://d/projects/shop/settings?section=functions#disk"), Some("shop")));
        assert!(nearly.body.starts_with("900 MB of its 10 GB is left. Once it's full, shop can't save new files. Make it larger in the project's settings, under Resources, for example to 20 GB."), "{}", nearly.body);
        let full = disk(true, Value::Null);
        assert!(full.title == "The disk of shop is full" && full.body.contains("The server's own disk has no room to make it larger."), "{}", full.body);
        let busy = of(&json!({"type": APP_BUSY, "payload": {"project": {"name": "shop"}, "overflow": false}}), "https://d").unwrap();
        assert_eq!((busy.title.as_str(), busy.link.as_deref(), busy.project.as_deref()), ("Too many visitors: shop", Some("https://d/projects/shop/settings"), Some("shop")));
        let away = of(&json!({"type": OVERFLOW_FAILED, "payload": {"project": {"name": "shop"}, "address": "https://shop.example.com", "why": "it answered 503"}}), "").unwrap();
        assert!(away.body.starts_with("Visitors that shop had no time for went to https://shop.example.com, which couldn't answer: it answered 503. They"), "{}", away.body);
        let limited = of(&json!({"type": OVERFLOW_FAILED, "payload": {"project": {"name": "shop"}, "address": "https://shop.example.com", "why": "it answered 429 TOO_MANY_REQUESTS"}}), "").unwrap();
        assert!(limited.body.contains("429 TOO_MANY_REQUESTS. The other host limits how much one address may ask"), "{}", limited.body);
        for (event, ..) in NOTIFIED {
            let bare = of(&json!({"type": event}), "").unwrap();
            assert!(!bare.title.is_empty() && !bare.body.is_empty() && bare.link.is_none(), "{event}");
        }
        assert_eq!(of(&json!({"type": "deployment.created"}), ""), None);
    }

    #[test]
    fn an_email_says_it_twice_and_escapes_it() {
        let mail = Mail { title: "A <b>", body: "x & y", link: Some("https://d/?a=1&b=2"), action: "Open", settings: None }.write();
        assert_eq!(mail.text, "A <b>\n\nx & y\n\nOpen: https://d/?a=1&b=2\n\n--\nSent by forkrail.");
        assert!(mail.html.contains("A &lt;b&gt;") && mail.html.contains("https://d/?a=1&amp;b=2") && !mail.html.contains("<b>"));
    }
}
