use anyhow::{bail, Context, Result};
use chrono::{DateTime, Datelike, Duration, FixedOffset, Local, NaiveDate, TimeZone};
use serde::{de::DeserializeOwned, Deserialize};

const SCOPE: &str = "https://www.googleapis.com/auth/calendar.readonly";
const API: &str = "https://www.googleapis.com/calendar/v3";

// ---------- Google-API-Datentypen (nur die Felder, die wir brauchen) ----------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CalendarList {
    items: Option<Vec<CalendarEntry>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CalendarEntry {
    id: String,
    summary: String,
    #[serde(default)]
    primary: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Events {
    items: Option<Vec<ApiEvent>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiEvent {
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    start: Option<ApiTime>,
    #[serde(default)]
    end: Option<ApiTime>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApiTime {
    date_time: Option<String>,
    date: Option<String>, // Ganztagesereignisse liefern nur ein Datum
}

// ---------- Internes Modell ----------

enum TerminZeit {
    Ganztag(NaiveDate),
    Zeitfenster(DateTime<Local>, DateTime<Local>),
}

struct Termin {
    titel: String,
    zeit: TerminZeit,
}

impl Termin {
    fn liegt_am(&self, d: NaiveDate) -> bool {
        match &self.zeit {
            TerminZeit::Ganztag(x) => *x == d,
            TerminZeit::Zeitfenster(s, _) => s.date_naive() == d,
        }
    }
}

impl ApiEvent {
    fn into_termin(self) -> Option<Termin> {
        if self.status.as_deref() == Some("cancelled") {
            return None;
        }
        let titel = self.summary.unwrap_or_else(|| "(ohne Titel)".to_string());
        let start = self.start.as_ref()?;

        let zeit = if let Some(dt) = &start.date_time {
            let s = DateTime::<FixedOffset>::parse_from_rfc3339(dt).ok()?;
            let s = s.with_timezone(&Local);
            let e = self
                .end
                .as_ref()
                .and_then(|e| e.date_time.as_deref())
                .and_then(|x| DateTime::<FixedOffset>::parse_from_rfc3339(x).ok())
                .map(|x| x.with_timezone(&Local))
                .unwrap_or(s);
            TerminZeit::Zeitfenster(s, e)
        } else if let Some(d) = &start.date {
            TerminZeit::Ganztag(NaiveDate::parse_from_str(d, "%Y-%m-%d").ok()?)
        } else {
            return None;
        };

        Some(Termin { titel, zeit })
    }
}

// ---------- Hilfsfunktionen ----------

async fn get_json<T: DeserializeOwned>(
    http: &reqwest::Client,
    token: &str,
    url: impl reqwest::IntoUrl,
) -> Result<T> {
    let resp = http.get(url).bearer_auth(token).send().await?;
    let status = resp.status();
    let body = resp.text().await?;
    if !status.is_success() {
        bail!("HTTP {status}: {}", body.chars().take(400).collect::<String>());
    }
    Ok(serde_json::from_str(&body).context("Antwort war kein erwartetes JSON")?)
}

fn wochentag(d: NaiveDate) -> &'static str {
    ["Montag", "Dienstag", "Mittwoch", "Donnerstag", "Freitag", "Samstag", "Sonntag"]
        [d.weekday().num_days_from_monday() as usize]
}

// ---------- Hauptprogramm ----------

#[tokio::main]
async fn main() -> Result<()> {
    // 1) OAuth: Geheimnis laden, Token holen (wird nach dem ersten Login
    //    in token_cache.json gespeichert, sodass der Login nur einmal nötig ist).
    let secret = yup_oauth2::read_application_secret("client_secret.json")
        .await
        .context("Konnte 'client_secret.json' nicht lesen.")?;

    let auth = yup_oauth2::DeviceFlowAuthenticator::builder(secret)
        .persist_tokens_to_disk("token_cache.json")
        .build()
        .await
        .context("OAuth-Authenticator konnte nicht erzeugt werden.")?;

    let token = auth
        .token(&[SCOPE])
        .await
        .context("Google-Anmeldung fehlgeschlagen (Hinweis: Eigenen Google-Account in der Cloud Console als Testbenutzer eintragen!)")?;
    let access_token = token
        .token()
        .context("Antwort enthielt keinen Access-Token")?
        .to_owned();

    let http = reqwest::Client::new();

    // 2) Zeitfenster: heute 00:00 bis übermorgen 00:00 (lokale Zeitzone)
    let heute = Local::now().date_naive();
    let mitternacht = heute.and_hms_opt(0, 0, 0).unwrap();
    let von = Local.from_local_datetime(&mitternacht).unwrap();
    let bis = Local.from_local_datetime(&(mitternacht + Duration::days(2))).unwrap();

    // 3) Alle Kalender des Accounts abrufen
    let liste: CalendarList =
        get_json(&http, &access_token, format!("{API}/users/me/calendarList")).await?;
    let kals = liste.items.unwrap_or_default();
    if kals.is_empty() {
        bail!("Es wurden keine Kalender gefunden.");
    }

    // 4) Termine je Kalender abrufen
    let mut termine: Vec<(String, Vec<Termin>)> = Vec::new();
    for kal in &kals {
        let url = reqwest::Url::parse_with_params(
         &format!("{API}/calendars/{}/events", kal.id),
        &[
            ("timeMin", von.to_rfc3339()),
            ("timeMax", bis.to_rfc3339()),
            ("singleEvents", "true".to_string()),
            ("orderBy", "startTime".to_string()),
            ("maxResults", "250".to_string()),
        ],
        )?;
        match get_json::<Events>(&http, &access_token, url).await {
            Ok(ev) => {
                let t: Vec<Termin> = ev
                    .items
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(ApiEvent::into_termin)
                    .collect();
                termine.push((kal.summary.clone(), t));
            }
            Err(e) => eprintln!(
                "Warnung: Kalender '{}' konnte nicht abgerufen werden: {e:#}",
                kal.summary
            ),
        }
    }

    // 5) Textausgabe: heute und morgen
    for (offset, label) in [(0i64, "HEUTE"), (1, "MORGEN")] {
        let tag = heute + Duration::days(offset);
        println!("\n===== {label}: {}, {}.{}.{} =====",
            wochentag(tag), tag.day(), tag.month(), tag.year());

        let mut etwas_gezeigt = false;
        for (name, evs) in &termine {
            let tagestermine: Vec<&Termin> =
                evs.iter().filter(|t| t.liegt_am(tag)).collect();
            if tagestermine.is_empty() {
                continue;
            }
            println!("  [{name}]");
            for t in tagestermine {
                match &t.zeit {
                    TerminZeit::Ganztag(_) => println!("    ganztägig     {}", t.titel),
                    TerminZeit::Zeitfenster(s, e) => println!(
                        "    {}–{}   {}",
                        s.format("%H:%M"),
                        e.format("%H:%M"),
                        t.titel
                    ),
                }
            }
            etwas_gezeigt = true;
        }
        if !etwas_gezeigt {
            println!("    (keine Termine)");
        }
    }
    println!();

    Ok(())
}
