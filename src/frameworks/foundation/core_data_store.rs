// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! PomeHLE snapshots live alongside the guest store. Never issue SQL against
//! the original database, whose private schema belongs to Apple's Core Data.
//! The snapshot is a binary plist written through the guest filesystem, so it
//! works on every host without touching private Core Data formats.

use crate::frameworks::foundation::ns_string;
use crate::fs::GuestPath;
use crate::objc::{id, msg, nil};
use crate::Environment;
use plist::{Dictionary, Value};
use std::io::Cursor;

pub(super) struct Record {
    pub entity: String,
    pub fields: Dictionary,
    /// Relationship property name -> record index (to-one) or array of
    /// record indices (to-many).
    pub relationships: Dictionary,
}
const APP_ID: &str = "PHCD";
const VERSION: i64 = 1;

fn companion(env: &mut Environment, url: id) -> Result<String, String> {
    if url == nil || !msg![env; url isFileURL] {
        return Err("Core Data requires a file URL".into());
    }
    let path: id = msg![env; url path];
    if path == nil {
        return Err("Missing store path".into());
    }
    let path = ns_string::to_rust_string(env, path).into_owned();
    if path.is_empty() {
        return Err("Missing store path".into());
    }
    Ok(format!("{path}.pomehle"))
}

fn encode(records: &[Record]) -> Result<Vec<u8>, String> {
    let mut entries = Vec::with_capacity(records.len());
    for record in records {
        let mut entry = Dictionary::new();
        entry.insert("entity".into(), Value::String(record.entity.clone()));
        entry.insert("fields".into(), Value::Dictionary(record.fields.clone()));
        if !record.relationships.is_empty() {
            entry.insert(
                "relationships".into(),
                Value::Dictionary(record.relationships.clone()),
            );
        }
        entries.push(Value::Dictionary(entry));
    }
    let mut root = Dictionary::new();
    root.insert("app".into(), Value::String(APP_ID.into()));
    root.insert("version".into(), Value::Integer(VERSION.into()));
    root.insert("records".into(), Value::Array(entries));
    let mut data = Vec::new();
    plist::to_writer_binary(&mut data, &Value::Dictionary(root)).map_err(|e| e.to_string())?;
    Ok(data)
}

fn decode(bytes: &[u8]) -> Result<Vec<Record>, String> {
    let value = Value::from_reader(Cursor::new(bytes)).map_err(|e| e.to_string())?;
    let root = value.as_dictionary().ok_or("Invalid Core Data snapshot")?;
    if root.get("app").and_then(|value| value.as_string()) != Some(APP_ID)
        || root
            .get("version")
            .and_then(|value| value.as_signed_integer())
            != Some(VERSION)
    {
        return Err("Unrecognized PomeHLE Core Data snapshot or unsupported version".into());
    }
    let entries = root
        .get("records")
        .and_then(|value| value.as_array())
        .ok_or("Invalid Core Data snapshot records")?;
    let mut records = Vec::with_capacity(entries.len());
    for entry in entries {
        let entry = entry.as_dictionary().ok_or("Invalid Core Data record")?;
        let entity = entry
            .get("entity")
            .and_then(|value| value.as_string())
            .ok_or("Invalid Core Data record entity")?
            .to_owned();
        let fields = entry
            .get("fields")
            .and_then(|value| value.as_dictionary())
            .ok_or("Invalid Core Data record fields")?
            .clone();
        let relationships = entry
            .get("relationships")
            .map(|value| {
                value
                    .as_dictionary()
                    .ok_or("Invalid Core Data record relationships")
                    .cloned()
            })
            .transpose()?
            .unwrap_or_default();
        records.push(Record {
            entity,
            fields,
            relationships,
        });
    }
    Ok(records)
}

pub(super) fn save(env: &mut Environment, url: id, records: &[Record]) -> Result<(), String> {
    let path = companion(env, url)?;
    if env.fs.exists(GuestPath::new(&path)) {
        let existing = env
            .fs
            .read(GuestPath::new(&path))
            .map_err(|_| "unreadable snapshot")?;
        decode(&existing)?; // never overwrite an unrelated or corrupt file
    }
    let bytes = encode(records)?;
    env.fs
        .write(GuestPath::new(&path), &bytes)
        .map_err(|error| format!("{error:?}"))
}

pub(super) fn load(env: &mut Environment, url: id) -> Result<Vec<Record>, String> {
    let path = companion(env, url)?;
    if !env.fs.exists(GuestPath::new(&path)) {
        return Ok(Vec::new());
    }
    let bytes = env
        .fs
        .read(GuestPath::new(&path))
        .map_err(|_| "unreadable snapshot")?;
    decode(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_roundtrip_and_validation() {
        let mut fields = Dictionary::new();
        fields.insert("title".into(), "海洋".into());
        fields.insert("data".into(), Value::Data(vec![0, 255]));
        let mut relationships = Dictionary::new();
        relationships.insert("target".into(), Value::Integer(1u64.into()));
        relationships.insert(
            "children".into(),
            Value::Array(vec![Value::Integer(0u64.into())]),
        );
        let records = vec![
            Record {
                entity: "Item".into(),
                fields,
                relationships,
            },
            Record {
                entity: "Other".into(),
                fields: Dictionary::new(),
                relationships: Dictionary::new(),
            },
        ];
        let encoded = encode(&records).unwrap();
        let decoded = decode(&encoded).unwrap();
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].entity, "Item");
        assert_eq!(decoded[0].fields, records[0].fields);
        assert_eq!(decoded[0].relationships, records[0].relationships);
        assert_eq!(decoded[1].entity, "Other");
        assert!(decoded[1].fields.is_empty());
        assert!(decoded[1].relationships.is_empty());
        assert!(decode(b"not a snapshot").is_err());
        let mut bogus = Dictionary::new();
        bogus.insert("app".into(), Value::String("XXXX".into()));
        let mut bytes = Vec::new();
        plist::to_writer_binary(&mut bytes, &Value::Dictionary(bogus)).unwrap();
        assert!(decode(&bytes).is_err());
    }
}
