/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! Read entity descriptions and equality fetch templates from compiled
//! Core Data models. Follow only the needed edges of the keyed archive:
//! models contain cycles, including entity-to-model back references.

use plist::{Dictionary, Value};
use std::collections::HashMap;
use std::io::Cursor;

#[derive(Default, Clone, Debug)]
pub(super) struct Model {
    pub entities: HashMap<String, Entity>,
    pub templates: HashMap<String, Template>,
}

#[derive(Clone, Debug)]
pub(super) enum PropertyKind {
    Attribute {
        attribute_type: u64,
    },
    Relationship {
        destination: Option<String>,
        to_many: bool,
        inverse: Option<String>,
    },
    Other,
}

#[derive(Clone, Debug)]
pub(super) struct Property {
    pub name: String,
    pub kind: PropertyKind,
    pub default: Option<Value>,
}

impl Property {
    pub fn is_to_many(&self) -> bool {
        matches!(self.kind, PropertyKind::Relationship { to_many: true, .. })
    }
}

#[derive(Default, Clone, Debug)]
pub(super) struct Entity {
    pub class: String,
    pub properties: HashMap<String, Property>,
    pub property_order: Vec<String>,
    pub parent: Option<String>,
}

#[derive(Default, Clone, Debug)]
pub(super) struct Template {
    pub entity: String,
    /// Pairs of property and substitution variable.
    pub filters: Vec<(String, String)>,
    /// Constant equality clauses. `None` is the `$null` constant (`== nil`).
    pub constants: Vec<(String, Option<Value>)>,
}

struct Archive<'a>(&'a [Value]);

impl<'a> Archive<'a> {
    fn object(&self, reference: &'a Value) -> Option<&'a Value> {
        let Some(uid) = reference.as_uid() else {
            // Keyed archives store primitive values (integers, strings,
            // direct flags) inline rather than as UID references.
            return Some(reference);
        };
        let index = usize::try_from(uid.get()).ok()?;
        if index == 0 {
            return None;
        }
        self.0.get(index)
    }

    fn dict(&self, object: &'a Dictionary, key: &str) -> Option<&'a Dictionary> {
        self.object(object.get(key)?)?.as_dictionary()
    }

    fn string(&self, object: &'a Dictionary, key: &str) -> Option<&'a str> {
        self.object(object.get(key)?)?.as_string()
    }

    fn entries(&self, object: &'a Dictionary) -> Option<Vec<(&'a str, &'a Dictionary)>> {
        let keys = object.get("NS.keys")?.as_array()?;
        let values = object.get("NS.objects")?.as_array()?;
        if keys.len() != values.len() {
            return None;
        }
        keys.iter()
            .zip(values)
            .map(|(key, value)| {
                Some((
                    self.object(key)?.as_string()?,
                    self.object(value)?.as_dictionary()?,
                ))
            })
            .collect()
    }

    fn property(&self, name: &str, object: &'a Dictionary) -> Option<Property> {
        let mut kind = PropertyKind::Other;
        if let Some(reference) = object.get("NSAttributeType") {
            let attribute_type = self.object(reference)?.as_unsigned_integer()?;
            kind = PropertyKind::Attribute { attribute_type };
        } else if let Some(reference) = object.get("NSMaxCount") {
            let max_count = self.object(reference)?.as_unsigned_integer()?;
            let destination = object
                .get("_NSDestinationEntityName")
                .and_then(|v| self.object(v))
                .and_then(|v| v.as_string())
                .map(str::to_owned);
            let inverse = object
                .get("_NSInverseRelationshipName")
                .and_then(|v| self.object(v))
                .and_then(|v| v.as_string())
                .map(str::to_owned);
            kind = PropertyKind::Relationship {
                destination,
                to_many: max_count == 0,
                inverse,
            };
        }
        let default = object
            .get("NSDefaultValue")
            .and_then(|v| self.object(v))
            .filter(|value| {
                matches!(
                    value,
                    Value::Boolean(_)
                        | Value::Integer(_)
                        | Value::Real(_)
                        | Value::String(_)
                        | Value::Date(_)
                        | Value::Data(_)
                )
            })
            .cloned();
        Some(Property {
            name: name.to_owned(),
            kind,
            default,
        })
    }

    fn entity(&self, object: &'a Dictionary) -> Option<Entity> {
        let mut entity = Entity {
            class: self
                .string(object, "NSClassNameForEntity")
                .unwrap_or("NSManagedObject")
                .into(),
            parent: self
                .dict(object, "NSSuperentity")
                .and_then(|p| self.string(p, "NSEntityName"))
                .map(str::to_owned),
            ..Entity::default()
        };
        for (name, property) in self.entries(self.dict(object, "NSProperties")?)? {
            entity.property_order.push(name.to_owned());
            entity
                .properties
                .insert(name.to_owned(), self.property(name, property)?);
        }
        Some(entity)
    }

    fn template(&self, request: &'a Dictionary) -> Option<Template> {
        let mut result = Template {
            entity: self
                .string(self.dict(request, "NSEntity")?, "NSEntityName")?
                .into(),
            ..Template::default()
        };
        let Some(reference) = request.get("NSPredicate") else {
            return Some(result);
        };
        if reference.as_uid()?.get() == 0 {
            return Some(result);
        }
        let predicate = self.object(reference)?.as_dictionary()?;
        // Never drop just one unsupported clause: doing so widens a fetch.
        if let Some(kind) = predicate.get("NSCompoundPredicateType") {
            if kind.as_unsigned_integer()? != 1 {
                return None;
            } // AND
            for child in self
                .dict(predicate, "NSSubpredicates")?
                .get("NS.objects")?
                .as_array()?
            {
                self.comparison(self.object(child)?.as_dictionary()?, &mut result)?;
            }
        } else {
            self.comparison(predicate, &mut result)?;
        }
        Some(result)
    }

    fn comparison(&self, predicate: &'a Dictionary, result: &mut Template) -> Option<()> {
        let op = self.dict(predicate, "NSPredicateOperator")?;
        if op.get("NSOperatorType")?.as_unsigned_integer()? != 4
            || op.get("NSModifier")?.as_unsigned_integer()? != 0
            || op.get("NSOptions")?.as_unsigned_integer()? != 0
            || op.get("NSNegate")?.as_boolean()?
        {
            return None;
        }
        let left = self.dict(predicate, "NSLeftExpression")?;
        let selector = self.string(left, "NSSelectorName")?;
        if !matches!(selector, "valueForKey:" | "valueForKeyPath:")
            || self
                .dict(left, "NSOperand")?
                .get("NSExpressionType")?
                .as_unsigned_integer()?
                != 1
        {
            return None;
        }
        let [arg] = self
            .dict(left, "NSArguments")?
            .get("NS.objects")?
            .as_array()?
            .as_slice()
        else {
            return None;
        };
        let property = self.string(self.object(arg)?.as_dictionary()?, "NSKeyPath")?;
        let right = self.dict(predicate, "NSRightExpression")?;
        match right.get("NSExpressionType")?.as_unsigned_integer()? {
            2 => result
                .filters
                .push((property.into(), self.string(right, "NSVariable")?.into())),
            0 => {
                let is_null_constant = match right.get("NSConstantValueClassName") {
                    Some(Value::Uid(uid)) if uid.get() == 0 => true,
                    Some(reference) => self
                        .object(reference)
                        .and_then(Value::as_string)
                        .is_some_and(|class| class == "$null"),
                    None => false,
                };
                if is_null_constant {
                    result.constants.push((property.into(), None));
                    return Some(());
                }
                let value = self.object(right.get("NSConstantValue")?)?;
                if !matches!(
                    value,
                    Value::Boolean(_) | Value::Integer(_) | Value::Real(_) | Value::String(_)
                ) {
                    return None;
                }
                result
                    .constants
                    .push((property.into(), Some(value.clone())));
            }
            _ => return None,
        }
        Some(())
    }
}

impl Model {
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let value = Value::from_reader(Cursor::new(bytes)).ok()?;
        let archive = value.as_dictionary()?;
        let a = Archive(archive.get("$objects")?.as_array()?);
        let root = a.dict(archive.get("$top")?.as_dictionary()?, "root")?;
        let mut model = Model::default();
        for (name, entity) in a.entries(a.dict(root, "NSEntities")?)? {
            model.entities.insert(name.into(), a.entity(entity)?);
        }
        if let Some(templates) = a.dict(root, "NSFetchRequestTemplates") {
            for (name, request) in a.entries(templates)? {
                if let Some(template) = a.template(request) {
                    model.templates.insert(name.into(), template);
                }
            }
        }
        Some(model)
    }

    /// Merge another model into this one (used by `+modelByMergingModels:`).
    pub fn merge(&mut self, other: Model) {
        self.entities.extend(other.entities);
        self.templates.extend(other.templates);
    }

    /// Names of an entity and all of its subentities.
    pub fn entity_family(&self, entity_name: &str) -> Vec<String> {
        let mut result = vec![entity_name.to_owned()];
        let mut index = 0;
        while index < result.len() {
            let parent = result[index].clone();
            index += 1;
            for (name, entity) in &self.entities {
                if entity.parent.as_deref() == Some(parent.as_str()) && !result.contains(name) {
                    result.push(name.clone());
                }
            }
        }
        result
    }

    /// All properties of an entity, including inherited ones.
    pub fn all_properties(&self, entity_name: &str) -> HashMap<String, Property> {
        let mut chain = Vec::new();
        let mut current = entity_name;
        let mut seen = 0;
        while let Some(entity) = self.entities.get(current) {
            chain.push(entity);
            seen += 1;
            if seen > 32 {
                break;
            }
            match entity.parent.as_deref() {
                Some(parent) => current = parent,
                None => break,
            }
        }
        let mut result = HashMap::new();
        for entity in chain.into_iter().rev() {
            result.extend(entity.properties.clone());
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_missing_or_invalid_archive_references() {
        let objects = [Value::from("$null"), Value::from("name")];
        let archive = Archive(&objects);
        for index in [0, 2, u64::MAX] {
            assert!(archive
                .object(&Value::Uid(plist::Uid::new(index)))
                .is_none());
        }
        assert!(Model::parse(b"not an archive").is_none());
    }

    #[test]
    fn parses_null_and_key_path_equality_templates() {
        fn archive_for(right_expression: Value) -> (Vec<Value>, Dictionary) {
            let mut left_operand = Dictionary::new();
            left_operand.insert("NSExpressionType".into(), Value::from(1u64));
            let mut argument = Dictionary::new();
            argument.insert("NSKeyPath".into(), Value::from("prototype.type"));
            let mut args = Dictionary::new();
            args.insert(
                "NS.objects".into(),
                Value::Array(vec![Value::Uid(plist::Uid::new(7))]),
            );
            let mut left = Dictionary::new();
            left.insert("NSSelectorName".into(), Value::from("valueForKeyPath:"));
            left.insert("NSExpressionType".into(), Value::from(3u64));
            left.insert("NSOperand".into(), Value::Uid(plist::Uid::new(1)));
            left.insert("NSArguments".into(), Value::Uid(plist::Uid::new(2)));
            let mut op = Dictionary::new();
            op.insert("NSOperatorType".into(), Value::from(4u64));
            op.insert("NSModifier".into(), Value::from(0u64));
            op.insert("NSOptions".into(), Value::from(0u64));
            op.insert("NSNegate".into(), Value::from(false));
            let mut predicate = Dictionary::new();
            predicate.insert("NSLeftExpression".into(), Value::Uid(plist::Uid::new(3)));
            predicate.insert("NSRightExpression".into(), Value::Uid(plist::Uid::new(4)));
            predicate.insert("NSPredicateOperator".into(), Value::Uid(plist::Uid::new(5)));
            let mut entity_ref = Dictionary::new();
            entity_ref.insert("NSEntityName".into(), Value::from("Unit"));
            let mut request = Dictionary::new();
            request.insert("NSEntity".into(), Value::Uid(plist::Uid::new(8)));
            request.insert("NSPredicate".into(), Value::Uid(plist::Uid::new(6)));
            let objects = vec![
                Value::from("$null"),
                Value::Dictionary(left_operand),
                Value::Dictionary(args),
                Value::Dictionary(left),
                right_expression,
                Value::Dictionary(op),
                Value::Dictionary(predicate),
                Value::Dictionary(argument),
                Value::Dictionary(entity_ref),
            ];
            (objects, request)
        }

        let (objects, request) = archive_for({
            let mut right = Dictionary::new();
            right.insert("NSExpressionType".into(), Value::from(0u64));
            right.insert(
                "NSConstantValueClassName".into(),
                Value::Uid(plist::Uid::new(0)),
            );
            Value::Dictionary(right)
        });
        let archive = Archive(&objects);
        let template = archive.template(&request).expect("null template");
        assert_eq!(template.entity, "Unit");
        assert_eq!(template.constants, vec![("prototype.type".into(), None)]);
        assert!(template.filters.is_empty());

        let (objects, request) = archive_for({
            let mut right = Dictionary::new();
            right.insert("NSExpressionType".into(), Value::from(0u64));
            right.insert("NSConstantValue".into(), Value::from("ship"));
            Value::Dictionary(right)
        });
        let archive = Archive(&objects);
        let template = archive.template(&request).expect("string template");
        assert_eq!(
            template.constants,
            vec![("prototype.type".into(), Some(Value::from("ship")))]
        );
    }
}
