use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use zeroize::Zeroizing;

use crate::{
    LegacyBackupAsrError, LegacyBackupAuthoredError, LegacyBackupCompanionSharedMemoryError,
    LegacyBackupCompatibilityError, LegacyBackupConfigurationError, LegacyBackupDocumentKind,
    LegacyBackupGroupSessionError, LegacyBackupImageError, LegacyBackupInventory,
    LegacyBackupMemoryEmbeddingError, LegacyBackupPricingError, LegacyBackupScheduledNoteError,
    LegacyBackupSessionError, LegacyBackupUsageError, LegacyImportSkip, LegacyImportSkipKind,
    LegacyImportSkipReason, plan_legacy_backup_compatibility,
};

/// Finds damage by planning smaller and smaller parts of a document, for
/// planning errors that do not name the record they stopped at.
#[derive(Debug, Default)]
pub(super) struct DamageSearch {
    removed: BTreeMap<LegacyBackupDocumentKind, usize>,
    repaired: BTreeSet<String>,
    repairs: usize,
}

const MAX_REPAIRS: usize = 200;
const LIMIT: &str = "$limit";

/// Documents whose size grows with chat history; a damaged setting or
/// character is found without planning them again and again.
pub(super) const HISTORY_DOCUMENTS: [LegacyBackupDocumentKind; 7] = [
    LegacyBackupDocumentKind::Sessions,
    LegacyBackupDocumentKind::GroupSessions,
    LegacyBackupDocumentKind::MemoryEmbeddings,
    LegacyBackupDocumentKind::UsageRecords,
    LegacyBackupDocumentKind::ModelPricingCache,
    LegacyBackupDocumentKind::CreationHelperSessions,
    LegacyBackupDocumentKind::LlmGenerationMetrics,
];

/// Documents nobody can write again; when every record of one is damaged the
/// import stops instead of finishing without them.
const AUTHORED_DOCUMENTS: [LegacyBackupDocumentKind; 6] = [
    LegacyBackupDocumentKind::Characters,
    LegacyBackupDocumentKind::Personas,
    LegacyBackupDocumentKind::Lorebooks,
    LegacyBackupDocumentKind::Sessions,
    LegacyBackupDocumentKind::GroupCharacters,
    LegacyBackupDocumentKind::GroupSessions,
];

/// Documents a source can lose without losing characters, chats or keys.
const EXPENDABLE_DOCUMENTS: [LegacyBackupDocumentKind; 9] = [
    LegacyBackupDocumentKind::Meta,
    LegacyBackupDocumentKind::Settings,
    LegacyBackupDocumentKind::ModelPricingCache,
    LegacyBackupDocumentKind::UsageRecords,
    LegacyBackupDocumentKind::AsrLearning,
    LegacyBackupDocumentKind::ImageLoras,
    LegacyBackupDocumentKind::PlaygroundGenerations,
    LegacyBackupDocumentKind::CreationHelperSessions,
    LegacyBackupDocumentKind::LlmGenerationMetrics,
];

impl DamageSearch {
    pub(super) fn repair(
        &mut self,
        inventory: &mut LegacyBackupInventory,
        error: &LegacyBackupCompatibilityError,
    ) -> Option<LegacyImportSkip> {
        self.repairs += 1;
        if self.repairs > MAX_REPAIRS {
            return None;
        }
        let kinds = location(error)?.0;
        kinds
            .iter()
            .find_map(|kind| self.repair_document(inventory, error, *kind))
            .or_else(|| {
                kinds
                    .iter()
                    .find_map(|kind| leave_out_document(inventory, error, *kind))
            })
    }

    fn repair_document(
        &mut self,
        inventory: &mut LegacyBackupInventory,
        error: &LegacyBackupCompatibilityError,
        kind: LegacyBackupDocumentKind,
    ) -> Option<LegacyImportSkip> {
        let position = inventory
            .documents
            .iter()
            .position(|document| document.kind == kind)?;
        let mut root =
            serde_json::from_slice::<Value>(&inventory.documents[position].bytes).ok()?;
        let suspects = location(error)?.0;
        let mut whole = inventory.clone();
        whole
            .documents
            .retain(|document| document.kind == kind || !suspects.contains(&document.kind));
        let mut light = whole.clone();
        light.documents.retain(|document| {
            document.kind == kind || !HISTORY_DOCUMENTS.contains(&document.kind)
        });
        let mut repair = [light, whole].into_iter().find_map(|probe| {
            let plan = |candidate: &Value| outcome(&probe, kind, candidate, error);
            (plan(&root) == Outcome::Same)
                .then(|| isolate(&root, &plan))
                .flatten()
        })?;
        let mut source_key = source_key(kind, &root, &repair);
        if !self.repaired.insert(source_key.clone()) {
            repair = repair.without_record()?;
            source_key = self::source_key(kind, &root, &repair);
        }
        if let (Edit::Remove, [Step::Index(_)], Some(records)) =
            (&repair.edit, repair.path.as_slice(), root.as_array())
        {
            let removed = self.removed.entry(kind).or_default();
            if *removed > 0 && records.len() == 1 && AUTHORED_DOCUMENTS.contains(&kind) {
                return None;
            }
            *removed += 1;
        }
        repair.apply(&mut root);
        inventory.documents[position].bytes = Zeroizing::new(serde_json::to_vec(&root).ok()?);
        Some(LegacyImportSkip {
            kind: LegacyImportSkipKind::LegacyValue,
            source_key,
            reason: LegacyImportSkipReason::MalformedLegacyValue,
        })
    }
}

fn leave_out_document(
    inventory: &mut LegacyBackupInventory,
    error: &LegacyBackupCompatibilityError,
    kind: LegacyBackupDocumentKind,
) -> Option<LegacyImportSkip> {
    if !EXPENDABLE_DOCUMENTS.contains(&kind) {
        return None;
    }
    let position = inventory
        .documents
        .iter()
        .position(|document| document.kind == kind)?;
    let document = inventory.documents.remove(position);
    let unchanged = plan_legacy_backup_compatibility(inventory.clone())
        .is_err_and(|next| location(&next) == location(error));
    if unchanged {
        inventory.documents.insert(position, document);
        return None;
    }
    Some(LegacyImportSkip {
        kind: LegacyImportSkipKind::LegacyValue,
        source_key: super::legacy_backup_compatibility::document_name(kind).to_owned(),
        reason: LegacyImportSkipReason::MalformedLegacyValue,
    })
}

/// What planning a candidate document leads to, from best to worst.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Outcome {
    Planned,
    /// The document fails at another field.
    Other(String),
    Same,
}

fn outcome(
    probe: &LegacyBackupInventory,
    kind: LegacyBackupDocumentKind,
    candidate: &Value,
    error: &LegacyBackupCompatibilityError,
) -> Outcome {
    let Ok(bytes) = serde_json::to_vec(candidate) else {
        return Outcome::Same;
    };
    let mut probe = probe.clone();
    if let Some(document) = probe
        .documents
        .iter_mut()
        .find(|document| document.kind == kind)
    {
        document.bytes = Zeroizing::new(bytes);
    }
    let Err(next) = plan_legacy_backup_compatibility(probe) else {
        return Outcome::Planned;
    };
    match (location(error), location(&next)) {
        (Some((_, before)), Some((kinds, after))) if kinds.contains(&kind) => {
            if after == before || after == "$" {
                Outcome::Same
            } else {
                Outcome::Other(after)
            }
        }
        _ => Outcome::Planned,
    }
}

/// The documents a planning error can come from and the field it names.
pub(super) fn location(
    error: &LegacyBackupCompatibilityError,
) -> Option<(Vec<LegacyBackupDocumentKind>, String)> {
    use LegacyBackupCompatibilityError as Error;
    use LegacyBackupDocumentKind as Kind;
    let (kinds, field) = match error {
        Error::Configuration(
            LegacyBackupConfigurationError::Malformed { document, field }
            | LegacyBackupConfigurationError::Orphan { document, field },
        )
        | Error::Authored(
            LegacyBackupAuthoredError::Malformed { document, field }
            | LegacyBackupAuthoredError::Orphan { document, field },
        ) => {
            let mut documents = vec![*document];
            if *document == Kind::GroupCharacters {
                documents.push(Kind::GroupSessions);
            }
            (documents, field.clone())
        }
        Error::Asr(LegacyBackupAsrError::Malformed { field }) => {
            (vec![Kind::AsrLearning], field.clone())
        }
        Error::Usage(LegacyBackupUsageError::Malformed { field }) => {
            (vec![Kind::UsageRecords], field.clone())
        }
        Error::Pricing(LegacyBackupPricingError::Malformed { field }) => {
            (vec![Kind::ModelPricingCache], field.clone())
        }
        Error::DirectSessions(
            LegacyBackupSessionError::Malformed { field }
            | LegacyBackupSessionError::Orphan { field },
        ) => (vec![Kind::Sessions], field.clone()),
        Error::GroupSessions(
            LegacyBackupGroupSessionError::Malformed { field }
            | LegacyBackupGroupSessionError::Orphan { field },
        ) => (vec![Kind::GroupSessions], field.clone()),
        Error::ScheduledNotes(
            LegacyBackupScheduledNoteError::Malformed { field }
            | LegacyBackupScheduledNoteError::Orphan { field },
        ) => (vec![Kind::CompanionScheduledNotes], field.clone()),
        Error::CompanionSharedMemory(LegacyBackupCompanionSharedMemoryError::Malformed {
            field,
        }) => (vec![Kind::CompanionSharedMemory], field.clone()),
        Error::MemoryEmbeddings(
            LegacyBackupMemoryEmbeddingError::Malformed { field }
            | LegacyBackupMemoryEmbeddingError::Conflict { field },
        ) => (vec![Kind::MemoryEmbeddings], field.clone()),
        Error::Images(LegacyBackupImageError::Malformed { field }) => (
            vec![Kind::ImageLoras, Kind::PlaygroundGenerations],
            field.clone(),
        ),
        Error::Configuration(LegacyBackupConfigurationError::LimitExceeded { document })
        | Error::Authored(LegacyBackupAuthoredError::LimitExceeded { document }) => {
            (vec![*document], LIMIT.to_owned())
        }
        Error::Asr(LegacyBackupAsrError::LimitExceeded) => {
            (vec![Kind::AsrLearning], LIMIT.to_owned())
        }
        Error::Pricing(LegacyBackupPricingError::LimitExceeded) => {
            (vec![Kind::ModelPricingCache], LIMIT.to_owned())
        }
        Error::DirectSessions(LegacyBackupSessionError::LimitExceeded { .. }) => {
            (vec![Kind::Sessions], LIMIT.to_owned())
        }
        Error::GroupSessions(LegacyBackupGroupSessionError::LimitExceeded { .. }) => {
            (vec![Kind::GroupSessions], LIMIT.to_owned())
        }
        Error::CompanionSharedMemory(LegacyBackupCompanionSharedMemoryError::LimitExceeded {
            ..
        }) => (vec![Kind::CompanionSharedMemory], LIMIT.to_owned()),
        Error::MemoryEmbeddings(LegacyBackupMemoryEmbeddingError::LimitExceeded { .. }) => {
            (vec![Kind::MemoryEmbeddings], LIMIT.to_owned())
        }
        Error::LlmMetrics(_) => (vec![Kind::LlmGenerationMetrics], "$".to_owned()),
        Error::InvalidMeta { .. } => (vec![Kind::Meta], "$".to_owned()),
        _ => return None,
    };
    Some((kinds, field))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Key(String),
    Index(usize),
}

#[derive(Debug, Clone, PartialEq)]
enum Edit {
    Set(Value),
    Remove,
}

#[derive(Debug, Clone, PartialEq)]
struct Repair {
    path: Vec<Step>,
    edit: Edit,
}

impl Repair {
    /// Leaves out the outermost record the repair is in.
    fn without_record(mut self) -> Option<Self> {
        let index = self
            .path
            .iter()
            .position(|step| matches!(step, Step::Index(_)))?;
        self.path.truncate(index + 1);
        self.edit = Edit::Remove;
        Some(self)
    }

    fn under(mut self, step: Step) -> Self {
        self.path.insert(0, step);
        self
    }

    fn apply(&self, root: &mut Value) {
        let Some((last, parents)) = self.path.split_last() else {
            if let Edit::Set(value) = &self.edit {
                *root = value.clone();
            }
            return;
        };
        let mut target = root;
        for step in parents {
            let next = match step {
                Step::Key(key) => target.get_mut(key),
                Step::Index(index) => target.get_mut(index),
            };
            let Some(next) = next else { return };
            target = next;
        }
        match (last, &self.edit) {
            (Step::Key(key), Edit::Set(value)) => target[key.as_str()] = value.clone(),
            (Step::Index(index), Edit::Set(value)) => target[*index] = value.clone(),
            (Step::Index(index), Edit::Remove) => {
                if let Some(items) = target.as_array_mut() {
                    items.remove(*index);
                }
            }
            (Step::Key(key), Edit::Remove) => {
                if let Some(object) = target.as_object_mut() {
                    object.remove(key);
                }
            }
        }
    }
}

/// The smallest change inside a failing value that stops it from failing.
fn isolate(value: &Value, plan: &dyn Fn(&Value) -> Outcome) -> Option<Repair> {
    let fails = |candidate: &Value| plan(candidate) == Outcome::Same;
    match value {
        Value::Array(items) => {
            let first = |count: usize| Value::Array(items[..count].to_vec());
            if items.is_empty() || fails(&first(0)) {
                return None;
            }
            let (mut passing, mut failing) = (0, items.len());
            while failing - passing > 1 {
                let middle = passing + (failing - passing) / 2;
                if fails(&first(middle)) {
                    failing = middle;
                } else {
                    passing = middle;
                }
            }
            let item = &items[passing];
            let before = if fails(&Value::Array(vec![item.clone()])) {
                &[][..]
            } else {
                &items[..passing]
            };
            let inner = isolate(item, &|candidate| {
                let mut records = before.to_vec();
                records.push(candidate.clone());
                plan(&Value::Array(records))
            });
            let repair = inner.unwrap_or(Repair {
                path: Vec::new(),
                edit: Edit::Remove,
            });
            Some(repair.under(Step::Index(passing)))
        }
        Value::Object(object) => {
            let plan_with = |key: &String, candidate: &Value| {
                let mut object = object.clone();
                object.insert(key.clone(), candidate.clone());
                plan(&Value::Object(object))
            };
            let mut best = None;
            'search: for (key, value) in object.iter().filter(|(key, _)| *key != "id") {
                for candidate in neutral_values(value) {
                    let outcome = plan_with(key, &candidate);
                    let better = match &outcome {
                        Outcome::Planned => true,
                        Outcome::Other(field) => best.is_none() && !field.ends_with(key.as_str()),
                        Outcome::Same => false,
                    };
                    if better {
                        best = Some((key, value, candidate));
                    }
                    if outcome == Outcome::Planned {
                        break 'search;
                    }
                }
            }
            let (key, value, neutral) = best?;
            let repair = isolate(value, &|candidate| plan_with(key, candidate)).unwrap_or(Repair {
                path: Vec::new(),
                edit: Edit::Set(neutral),
            });
            Some(repair.under(Step::Key(key.clone())))
        }
        Value::String(text) => {
            let mut document = serde_json::from_str::<Value>(text)
                .ok()
                .filter(|document| document.is_array() || document.is_object())?;
            isolate(&document, &|candidate| {
                plan(&Value::String(candidate.to_string()))
            })?
            .apply(&mut document);
            Some(Repair {
                path: Vec::new(),
                edit: Edit::Set(Value::String(document.to_string())),
            })
        }
        _ => None,
    }
}

fn neutral_values(value: &Value) -> Vec<Value> {
    let candidates = match value {
        Value::Null => vec!["".into(), 0.into(), false.into(), "[]".into(), "{}".into()],
        Value::Array(_) => vec![Value::Array(Vec::new()), Value::Null, "[]".into()],
        Value::Object(_) => vec![Value::Null, Value::Object(Default::default()), "{}".into()],
        Value::Bool(_) => vec![Value::Null, false.into(), 0.into(), "".into()],
        Value::Number(_) => vec![Value::Null, 0.into(), 1.into(), "".into()],
        Value::String(_) => vec![
            Value::Null,
            "".into(),
            "[]".into(),
            "{}".into(),
            0.into(),
            false.into(),
        ],
    };
    candidates
        .into_iter()
        .chain([Value::Array(Vec::new()), "Unknown".into()])
        .filter(|candidate| candidate != value)
        .collect()
}

fn source_key(kind: LegacyBackupDocumentKind, root: &Value, repair: &Repair) -> String {
    let mut key = super::legacy_backup_compatibility::document_name(kind).to_owned();
    let mut value = Some(root);
    for step in &repair.path {
        value = value.and_then(|value| match step {
            Step::Key(name) => value.get(name),
            Step::Index(index) => value.get(index),
        });
        key.push(':');
        match step {
            Step::Key(name) => key.push_str(name),
            Step::Index(index) => match value
                .and_then(|value| value.get("id"))
                .and_then(Value::as_str)
            {
                Some(id) => key.push_str(id),
                None => key.push_str(&index.to_string()),
            },
        }
    }
    key
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn repaired(value: Value, fails: &dyn Fn(&Value) -> bool) -> Value {
        let repair = isolate(&value, &|candidate| {
            if fails(candidate) {
                Outcome::Same
            } else {
                Outcome::Planned
            }
        })
        .expect("repair");
        let mut value = value;
        repair.apply(&mut value);
        value
    }

    #[test]
    fn only_the_damaged_value_is_cleared() {
        let value = json!([
            {"id": "a", "crop": 1, "scenes": [{"id": "s", "text": "kept"}]},
            {"id": "b", "crop": -5, "scenes": [{"id": "t", "text": "kept"}]}
        ]);
        let fails = |value: &Value| {
            value
                .as_array()
                .expect("array")
                .iter()
                .any(|row| row["crop"].as_i64().is_some_and(|crop| crop < 0))
        };
        assert_eq!(
            repaired(value, &fails),
            json!([
                {"id": "a", "crop": 1, "scenes": [{"id": "s", "text": "kept"}]},
                {"id": "b", "crop": null, "scenes": [{"id": "t", "text": "kept"}]}
            ])
        );
    }

    #[test]
    fn damage_inside_a_json_text_keeps_the_rest_of_the_text() {
        let fails = |value: &Value| {
            value["rows"]
                .as_str()
                .and_then(|text| serde_json::from_str::<Vec<Value>>(text).ok())
                .is_some_and(|rows| rows.iter().any(|row| row["bad"] == json!(true)))
        };
        let value = json!({"rows": "[{\"text\":\"one\"},{\"bad\":true,\"text\":\"two\"}]"});
        assert_eq!(
            repaired(value, &fails)["rows"],
            json!("[{\"text\":\"one\"},{\"bad\":null,\"text\":\"two\"}]")
        );
    }

    #[test]
    fn a_record_that_cannot_be_repaired_is_removed() {
        let fails = |value: &Value| {
            value
                .as_array()
                .expect("array")
                .iter()
                .any(|row| row["id"] == json!("bad"))
        };
        assert_eq!(
            repaired(json!([{"id": "good"}, {"id": "bad"}]), &fails),
            json!([{"id": "good"}])
        );
    }
}
