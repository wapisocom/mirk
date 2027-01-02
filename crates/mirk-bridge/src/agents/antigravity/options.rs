//! Access and model of a session. `agy acp` offers them as options of the session, each with the
//! values that this account may use.

use super::super::rpc::Rpc;
use super::super::{Access, AgentError};
use super::approvals::one_line;
use super::server::plain_error;
use super::OPTION_LIMIT;
use serde_json::{json, Value};

/// The levels a model id can end with, the usual one first.
const LEVELS: [&str; 6] = ["medium", "high", "low", "xhigh", "max", "none"];

pub(super) struct SessionOptions {
    rpc: Rpc,
    session: String,
    /// All options as agy last told them.
    options: Value,
}

impl SessionOptions {
    pub(super) fn new(rpc: Rpc, session: &str, opened: &Value) -> Self {
        Self {
            rpc,
            session: session.to_string(),
            options: opened["configOptions"].clone(),
        }
    }

    fn find(&self, id: &str) -> Option<&Value> {
        let options = self.options.as_array()?;
        options
            .iter()
            .find(|option| option["id"] == id)
            .or_else(|| options.iter().find(|option| option["category"] == id))
    }

    async fn set(&mut self, id: &str, value: &str) -> Result<(), AgentError> {
        let Some(option) = self.find(id) else {
            return Ok(());
        };
        if option["currentValue"] == value {
            return Ok(());
        }
        let params = json!({"sessionId": &self.session, "configId": &option["id"], "value": value});
        let answer = self
            .rpc
            .request("session/set_config_option", params, Some(OPTION_LIMIT))
            .await
            .map_err(plain_error)?;
        // One option can change the others: the levels belong to the model.
        if answer["configOptions"].is_array() {
            self.options = answer["configOptions"].clone();
        }
        Ok(())
    }

    /// Always set, because the person's own settings may start sessions with more freedom than
    /// they chose in Mirk.
    pub(super) async fn set_access(&mut self, access: Access) -> Result<(), AgentError> {
        let wanted = match access {
            // Mirk itself answers what agy asks in these modes.
            Access::ReadOnly | Access::Plan | Access::Ask => "default",
            Access::AutoEdit | Access::Auto | Access::FullAuto => "accept-edits",
        };
        let Some(mode) = self.find("mode") else {
            let params = json!({"sessionId": &self.session, "modeId": wanted});
            let set = self
                .rpc
                .request("session/set_mode", params, Some(OPTION_LIMIT));
            return set.await.map(|_| ()).map_err(plain_error);
        };
        // Without it every edit is asked for, which is never too much freedom.
        let offered = values(mode).any(|(value, _)| value == wanted);
        let wanted = if offered { wanted } else { "default" };
        self.set("mode", wanted).await?;
        if self
            .find("mode")
            .is_some_and(|mode| mode["currentValue"] == wanted)
        {
            Ok(())
        } else {
            Err(AgentError::Failed(
                "Antigravity did not accept the access you chose, so nothing was sent.".to_string(),
            ))
        }
    }

    /// `None` and `auto` leave the choice to Antigravity.
    pub(super) async fn set_model(
        &mut self,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<(), AgentError> {
        let mut effort = effort.map(str::to_string);
        if let Some(wanted) = model.filter(|model| !model.is_empty() && *model != "auto") {
            let choice = self
                .find("model")
                .and_then(|option| choose_model(wanted, effort.as_deref(), option));
            let Some(choice) = choice else {
                return Err(AgentError::Failed(format!(
                    "Antigravity does not offer the model {} to this account. Choose another one.",
                    one_line(wanted, 100)
                )));
            };
            self.set("model", &choice.model).await?;
            effort = choice.effort;
        }
        let level = effort.and_then(|effort| {
            let offered = self.find("thought_level")?;
            let level = same_level(&effort).iter().find_map(|level| {
                values(offered).find(|(value, name)| {
                    value.eq_ignore_ascii_case(level) || name.eq_ignore_ascii_case(level)
                })
            })?;
            Some(level.0.to_string())
        });
        if let Some(level) = level {
            self.set("thought_level", &level).await?;
        }
        Ok(())
    }
}

/// The values of an option with their names; they may come in groups.
fn values(option: &Value) -> impl Iterator<Item = (&str, &str)> {
    let entries = option["options"].as_array().into_iter().flatten();
    entries
        .flat_map(|entry| match entry["options"].as_array() {
            Some(group) => group.iter().collect(),
            None => vec![entry],
        })
        .filter_map(|entry| {
            let value = entry["value"].as_str()?;
            Some((value, entry["name"].as_str().unwrap_or(value)))
        })
}

/// The names agy may use for one of Mirk's levels.
fn same_level(effort: &str) -> &'static [&'static str] {
    match effort.to_ascii_lowercase().as_str() {
        "none" => &["none"],
        "low" => &["low"],
        "medium" => &["medium"],
        "high" => &["high"],
        "max" => &["max", "xhigh", "extra"],
        "xhigh" => &["xhigh", "extra", "max"],
        _ => &[],
    }
}

#[derive(Debug, PartialEq)]
struct Choice {
    model: String,
    /// Still to be set as a level of its own.
    effort: Option<String>,
}

/// Finds a model that was listed by `agy models`, or a family of them without the level, among those
/// the session offers. The two lists need not write levels the same way.
fn choose_model(wanted: &str, effort: Option<&str>, option: &Value) -> Option<Choice> {
    let offered = |id: &str| values(option).any(|(value, _)| value == id);
    let choice = |model: &str, effort: Option<&str>| {
        Some(Choice {
            model: model.to_string(),
            effort: effort.map(str::to_string),
        })
    };
    if offered(wanted) {
        return choice(wanted, effort);
    }
    let with_level = |level: &str| Some(format!("{wanted}-{level}")).filter(|id| offered(id));
    let of_effort = effort.and_then(|e| same_level(e).iter().find_map(|level| with_level(level)));
    if let Some(model) = of_effort {
        return choice(&model, None);
    }
    let current = option["currentValue"].as_str().filter(|current| {
        let level = current
            .strip_prefix(wanted)
            .and_then(|rest| rest.strip_prefix('-'));
        level.is_some_and(|level| LEVELS.contains(&level))
    });
    if let Some(current) = current {
        return choice(current, None);
    }
    if let Some(model) = LEVELS.iter().find_map(|level| with_level(level)) {
        return choice(&model, None);
    }
    let (family, level) = wanted.rsplit_once('-')?;
    (LEVELS.contains(&level) && offered(family))
        .then(|| choice(family, effort.or(Some(level))))
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(current: &str, ids: &[&str]) -> Value {
        let options: Vec<Value> = ids
            .iter()
            .map(|id| json!({"value": id, "name": id}))
            .collect();
        json!({"id": "model", "currentValue": current, "options": options})
    }

    fn chosen(
        wanted: &str,
        effort: Option<&str>,
        option: &Value,
    ) -> Option<(String, Option<String>)> {
        choose_model(wanted, effort, option).map(|c| (c.model, c.effort))
    }

    #[test]
    fn levels_are_found_in_the_model_id_or_beside_it() {
        let some = |model: &str, effort: Option<&str>| {
            Some((model.to_string(), effort.map(str::to_string)))
        };
        let in_id = offer(
            "pro-low",
            &["pro-low", "pro-high", "neon-high", "neon-xhigh", "solo"],
        );
        assert_eq!(
            chosen("solo", Some("high"), &in_id),
            some("solo", Some("high"))
        );
        assert_eq!(chosen("pro", Some("high"), &in_id), some("pro-high", None));
        assert_eq!(
            chosen("neon", Some("max"), &in_id),
            some("neon-xhigh", None)
        );
        // The level this session already has, else the usual one.
        assert_eq!(chosen("pro", None, &in_id), some("pro-low", None));
        assert_eq!(chosen("neon", None, &in_id), some("neon-high", None));
        assert_eq!(chosen("so", None, &in_id), None);
        assert_eq!(chosen("gemini-9", None, &in_id), None);

        let beside = offer("pro", &["pro", "neon"]);
        assert_eq!(
            chosen("pro", Some("low"), &beside),
            some("pro", Some("low"))
        );
        assert_eq!(
            chosen("neon-high", None, &beside),
            some("neon", Some("high"))
        );
        assert_eq!(chosen("neon-fast", None, &beside), None);
    }

    #[test]
    fn values_may_come_in_groups() {
        let option = json!({"options": [
            {"group": "g", "name": "Gemini", "options": [{"value": "a", "name": "A"}, {"value": "b"}]},
        ]});
        assert_eq!(
            values(&option).collect::<Vec<_>>(),
            [("a", "A"), ("b", "b")]
        );
    }
}
