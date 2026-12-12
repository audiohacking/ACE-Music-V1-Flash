//! The library: song records, workspaces, playlists, uploads and saved prompts.
//! Images and audio are computed by Python; Rust owns records and collection mutations.
use super::{
    App, new_id,
    store::{Job, now},
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{collections::HashMap, fs};
use unicode_casefold::UnicodeCaseFold;

fn short(text: &str, length: usize) -> String {
    text.chars().take(length).collect()
}
fn string(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

/// Empty values ("", 0, false, null, [], {}) count as absent and fall back to the default.
pub(super) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64() != Some(0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

/// Prompt and song text fields accept any JSON value and store its text form (True, None, 1.5).
/// Keep that conversion here instead of silently turning numbers, booleans or null into "".
pub(super) fn text(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(value) => value.clone(),
        Value::Number(value) => {
            let number = value.to_string();
            if let Some((mantissa, exponent)) = number.split_once('e')
                && let Ok(exponent) = exponent.parse::<i32>()
            {
                format!("{mantissa}e{exponent:+03}")
            } else {
                number
            }
        }
        Value::Array(values) => format!(
            "[{}]",
            values.iter().map(repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(values) => format!(
            "{{{}}}",
            values
                .iter()
                .map(|(key, value)| format!("{}: {}", repr(&json!(key)), repr(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn repr(value: &Value) -> String {
    let Value::String(value) = value else {
        return text(value);
    };
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut result = String::from(quote);
    for character in value.chars() {
        match character {
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            '\\' => result.push_str("\\\\"),
            value if value == quote => {
                result.push('\\');
                result.push(value);
            }
            value if value.is_control() || (value.is_whitespace() && value != ' ') => {
                let code = value as u32;
                result.push_str(&if code <= 255 {
                    format!("\\x{code:02x}")
                } else if code <= 65535 {
                    format!("\\u{code:04x}")
                } else {
                    format!("\\U{code:08x}")
                });
            }
            value => result.push(value),
        }
    }
    result.push(quote);
    result
}

fn prompt_text(value: &Value) -> String {
    if truthy(value) {
        text(value).trim().to_owned()
    } else {
        String::new()
    }
}

pub fn song(options: &Value, input: &Value) -> Value {
    let mut title = String::new();
    for line in string(&options["lyrics"]).lines() {
        // library.default_title removes only complete [tags], leaving unmatched brackets.
        let mut clean = String::new();
        let mut rest = line;
        while let Some(start) = rest.find('[') {
            let Some(end) = rest[start..].find(']') else {
                break;
            };
            clean.push_str(&rest[..start]);
            rest = &rest[start + end + 1..];
        }
        clean.push_str(rest);
        if !clean.trim().is_empty() {
            title = short(clean.trim(), 40);
            break;
        }
    }
    if title.is_empty() {
        title = short(
            &string(&options["caption"])
                .split_whitespace()
                .take(6)
                .collect::<Vec<_>>()
                .join(" "),
            40,
        );
    }
    let workspace = if truthy(&input["workspace"]) {
        input["workspace"].clone()
    } else {
        json!("default")
    };
    json!({"title": title, "rating": 0, "workspace": workspace})
}

impl App {
    /// History: the saved duration, the live status, newest first, paged.
    pub(super) fn history(&self, query: &HashMap<String, String>) -> Result<Value> {
        let get = |name| query.get(name).map(String::as_str).unwrap_or("");
        let offset: usize = if get("offset").is_empty() {
            0
        } else {
            get("offset").parse()?
        };
        let needle: String = get("q").trim().case_fold().collect();
        let store = self.store.lock().unwrap();
        let library = store.document(
            "library",
            json!({"workspaces":[{"id":"default","name":""}],"playlists":[]}),
        )?;
        let members = if get("playlist").is_empty() {
            None
        } else {
            Some(
                library["playlists"]
                    .as_array()
                    .context("Invalid playlists")?
                    .iter()
                    .find(|p| p["id"] == get("playlist"))
                    .context("Unknown playlist")?["songs"]
                    .clone(),
            )
        };
        let mut rows = Vec::new();
        for job in store.jobs()? {
            if let Some(checkpoint) = &job.checkpoint
                && !self.root.join(&job.id).join(checkpoint).is_file()
            {
                continue;
            }
            let public_song = job.public()["song"].clone();
            if !get("workspace").is_empty() && public_song["workspace"] != get("workspace") {
                continue;
            }
            // The liked filter keeps only songs with a positive rating; the sort still
            // orders whatever is shown.
            if get("liked") == "1" && job.song["rating"].as_i64().unwrap_or(0) <= 0 {
                continue;
            }
            if let Some(members) = &members
                && !members
                    .as_array()
                    .context("Invalid playlist")?
                    .contains(&json!(job.id))
            {
                continue;
            }
            if !needle.is_empty()
                && ![
                    &public_song["title"],
                    &job.options["caption"],
                    &job.options["lyrics"],
                    &job.options["seed"],
                    &json!(job.id),
                ]
                .iter()
                .any(|v| {
                    v.as_str()
                        .map(String::from)
                        .unwrap_or_else(|| v.to_string())
                        .case_fold()
                        .collect::<String>()
                        .contains(&needle)
                })
            {
                continue;
            }
            let mut row = public_song;
            row["id"] = json!(job.id);
            row["caption"] = json!(short(
                &string(&job.options["caption"])
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" "),
                120
            ));
            row["status"] = json!(job.public_status());
            row["updated"] = json!(job.updated);
            row["seconds"] = json!(job.saved_samples as f64 / 48000.0);
            row["seed"] = job.options["seed"].clone();
            rows.push(row);
        }
        let sort = get("sort");
        if !matches!(sort, "" | "newest" | "oldest" | "liked") {
            bail!("Invalid history sort");
        }
        rows.sort_by(|a, b| {
            let rating = |v: &Value| v["rating"].as_i64().unwrap_or(0);
            (rating(a) < 0)
                .cmp(&(rating(b) < 0))
                .then_with(|| {
                    if sort == "liked" {
                        rating(b).cmp(&rating(a))
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
                .then_with(|| {
                    let ordering = a["updated"]
                        .as_f64()
                        .unwrap_or(0.0)
                        .total_cmp(&b["updated"].as_f64().unwrap_or(0.0));
                    if sort == "oldest" {
                        ordering
                    } else {
                        ordering.reverse()
                    }
                })
        });
        let more = rows.len() > offset.saturating_add(20);
        Ok(
            json!({"sessions":rows.into_iter().skip(offset).take(20).collect::<Vec<_>>(),"more":more}),
        )
    }

    pub(super) fn collections(&self, changes: Option<Value>) -> Result<Value> {
        let _admission = self.admission.lock().unwrap();
        let mut store = self.store.lock().unwrap();
        let mut value = store.document(
            "library",
            json!({"workspaces":[{"id":"default","name":""}],"playlists":[]}),
        )?;
        if let Some(data) = changes {
            let action = string(&data["action"]);
            if let Some((verb, noun @ ("workspace" | "playlist"))) = action.split_once('_') {
                let items = value[format!("{noun}s")]
                    .as_array_mut()
                    .context("Invalid collections")?;
                match verb {
                    "create" => {
                        let name = data.get("name").context("'name'")?;
                        let mut item = json!({"id":&new_id()[..12],"name":name});
                        if noun == "playlist" {
                            item["songs"] = json!([]);
                        }
                        items.push(item);
                    }
                    "rename" => {
                        items
                            .iter_mut()
                            .find(|v| v["id"] == data["id"])
                            .context("Unknown collection")?["name"] = data["name"].clone()
                    }
                    "delete" => {
                        items.retain(|v| v["id"] != data["id"] || v["id"] == "default");
                        if noun == "workspace" && data["id"] != "default" {
                            for mut job in store.jobs()? {
                                if job.song["workspace"] == data["id"] {
                                    job.song["workspace"] = json!("default");
                                    store.save(&job, vec![])?;
                                }
                            }
                        }
                    }
                    _ => bail!("Unknown collection action"),
                }
            } else if matches!(action, "add_song" | "remove_song") {
                let playlist = value["playlists"]
                    .as_array_mut()
                    .context("Invalid playlists")?
                    .iter_mut()
                    .find(|p| p["id"] == data["id"])
                    .context("Unknown playlist")?;
                let songs = playlist["songs"]
                    .as_array_mut()
                    .context("Invalid playlist")?;
                songs.retain(|id| id != &data["song"]);
                if action == "add_song" {
                    songs.push(data["song"].clone());
                }
            } else {
                bail!("Unknown library action");
            }
            store.put_document("library", &value)?;
        }
        Ok(value)
    }

    pub(super) fn prompts(&self, changes: Option<Value>) -> Result<Value> {
        let _admission = self.admission.lock().unwrap();
        let store = self.store.lock().unwrap();
        let mut value = store.document("prompts", json!({"prompts":[]}))?;
        // Prompts.mine keeps the newest occurrence of each description/lyrics pair.
        let mut seen = std::collections::HashSet::new();
        value["prompts"]
            .as_array_mut()
            .context("Invalid prompts")?
            .retain(|prompt| {
                seen.insert((
                    string(&prompt["caption"]).to_owned(),
                    string(&prompt["lyrics"]).to_owned(),
                ))
            });
        let Some(data) = changes else {
            return Ok(value);
        };
        let prompts = value["prompts"].as_array_mut().context("Invalid prompts")?;
        let action = string(&data["action"]);
        let fields = ["name", "caption", "lyrics", "language", "style"];
        let result;
        if action == "save" {
            let caption = prompt_text(&data["caption"]);
            if caption.is_empty() {
                bail!("A prompt needs a description");
            }
            if let Some(found) = prompts
                .iter()
                .find(|p| p["caption"] == caption && p["lyrics"] == prompt_text(&data["lyrics"]))
            {
                return Ok(found.clone());
            }
            let mut prompt = json!({"id":format!("m{}",&new_id()[..6]),"created":now()});
            for field in fields {
                prompt[field] = json!(prompt_text(&data[field]));
            }
            if prompt["name"] == "" {
                prompt["name"] = json!(short(
                    &caption
                        .split_whitespace()
                        .take(8)
                        .collect::<Vec<_>>()
                        .join(" "),
                    60
                ));
            }
            result = prompt.clone();
            prompts.insert(0, prompt);
        } else {
            let index = prompts
                .iter()
                .position(|p| p["id"] == data["id"])
                .with_context(|| format!("No saved prompt {}", text(&data["id"])))?;
            if action == "delete" {
                result = prompts.remove(index);
            } else if action == "update" {
                for field in fields {
                    if data.get(field).is_some() {
                        prompts[index][field] = json!(text(&data[field]).trim());
                    }
                }
                result = prompts[index].clone();
            } else {
                bail!("Unknown prompt action {action}");
            }
        }
        store.put_document("prompts", &value)?;
        Ok(result)
    }

    pub(super) fn update_song(&self, id: &str, data: Value) -> Result<Value> {
        let _admission = self.admission.lock().unwrap();
        let describe = data.get("caption").is_some() || data.get("lyrics").is_some();
        if describe {
            self.get_session(id)?;
        }
        let mut store = self.store.lock().unwrap();
        let mut job = store.get(id)?;
        if describe {
            if job.options.get("upload").is_none() {
                bail!("Only an uploaded song's description and lyrics can be changed");
            }
            for key in ["caption", "lyrics"] {
                if data.get(key).is_some() {
                    job.options[key] = json!(text(&data[key]).trim());
                }
            }
            if string(&job.options["caption"]).chars().count()
                + string(&job.options["lyrics"]).chars().count()
                > 4096
            {
                bail!("The description and lyrics must fit 4096 characters together");
            }
            // Describing a song saves it, so it also moves up in the history.
            job.updated = now();
        }
        for key in ["title", "rating", "workspace"] {
            if data.get(key).is_some() {
                job.song[key] = data[key].clone();
            }
        }
        store.save(&job, vec![])?;
        let finished = self.root.join(id).join("cover-3.png").is_file();
        Ok(job.public_with_cover(finished)["song"].clone())
    }

    pub(super) fn upload(&self, name: &str, workspace: &str, bytes: &[u8]) -> Result<Value> {
        let id = new_id();
        let directory = self.root.join(&id);
        fs::create_dir_all(&directory)?;
        fs::write(directory.join("upload"), bytes)?;
        let decoded = self.engine().call("upload", json!({"id":id,"name":name}))?;
        fs::remove_file(directory.join("upload"))?;
        let options = decoded["options"].clone();
        let mut song = song(&options, &json!({"workspace":workspace}));
        song["title"] = decoded["title"].clone();
        let job = Job {
            id,
            status: "complete".into(),
            saved_status: "complete".into(),
            enqueued: false,
            loaded: true,
            options: options.clone(),
            input: options,
            parameter_contract: json!({"schema":"upload"}),
            song,
            attempt: String::new(),
            checkpoint: None,
            samples: decoded["samples"]
                .as_u64()
                .context("Missing audio length")?,
            saved_samples: decoded["samples"]
                .as_u64()
                .context("Missing audio length")?,
            group_key: String::new(),
            capacity: 1,
            updated: now(),
            elapsed: 0.0,
            intent: None,
            engine_seq: 0,
            reserved: false,
        };
        self.store.lock().unwrap().save(
            &job,
            vec![json!({"event":"audio","start":0,"end":job.samples,"sample_rate":48000,"retained":true}),
                 json!({"event":"status","status":"complete","samples":job.samples})],
        )?;
        Ok(job.public())
    }
}
