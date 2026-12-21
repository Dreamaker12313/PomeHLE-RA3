/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `NSPersistentStoreCoordinator` and related Core Data classes.
//!
//! This implements the subset of Core Data needed by 32-bit apps: model
//! loading (`momd` keyed archives), fetch templates, in-memory managed
//! objects with `@dynamic` accessors, grouping fetched results, and a
//! PomeHLE-owned SQLite snapshot beside the guest store path.

use crate::dyld::{ConstantExports, HostConstant};
use crate::frameworks::foundation::core_data_model::{Entity, Model, Property, PropertyKind};
use crate::frameworks::foundation::core_data_store;
use crate::frameworks::foundation::ns_string;
use crate::frameworks::foundation::{NSInteger, NSUInteger};
use crate::fs::GuestPath;
use crate::mem::{ConstPtr, ConstVoidPtr, MutPtr, Ptr};
use crate::objc::{
    add_host_method_if_absent, autorelease, id, msg, msg_class, nil, objc_classes, release, retain,
    Class, ClassExports, HostObject, NSZonePtr, ObjC, IMP, SEL,
};
use plist::{Dictionary, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Cursor;

// MARK: - NSPersistentStoreCoordinator

#[derive(Default)]
struct NSPersistentStoreCoordinatorHostObject {
    /// `NSManagedObjectModel*`
    managed_object_model: id,
    /// `NSArray<NSPersistentStore*>*`
    persistent_stores: id,
    /// Objects inserted or loaded from the snapshot. Retained here so they
    /// outlive the seeding loop that created them.
    records: Vec<id>,
    /// Fast membership index mirroring `records`.
    record_set: HashSet<id>,
    /// Per-entity view of `records` so fetches don't scan unrelated entities.
    records_by_entity: HashMap<String, Vec<id>>,
    /// Whether the on-disk snapshot has been loaded into `records`.
    loaded: bool,
}
impl HostObject for NSPersistentStoreCoordinatorHostObject {}

fn managed_object_entity_name(env: &crate::Environment, object: id) -> Option<String> {
    let host = env
        .objc
        .get_host_object(object)?
        .as_any()
        .downcast_ref::<NSManagedObjectHostObject>()?;
    if host.entity == nil {
        return None;
    }
    let entity = env
        .objc
        .get_host_object(host.entity)?
        .as_any()
        .downcast_ref::<NSEntityDescriptionHostObject>()?;
    Some(entity.native_name.clone())
}

// MARK: - NSPersistentStore

#[derive(Default)]
struct NSPersistentStoreHostObject {
    /// `NSString*`
    type_: id,
    /// `NSURL*`
    url: id,
    /// `NSDictionary*`
    options: id,
    /// `NSPersistentStoreCoordinator*` — weak
    coordinator: id,
}
impl HostObject for NSPersistentStoreHostObject {}

// MARK: - NSManagedObjectModel

#[derive(Default)]
struct NSManagedObjectModelHostObject {
    /// `NSArray<NSEntityDescription*>*`
    entities: id,
    /// Parsed compiled model (`mom` / `momd`).
    model: Option<Model>,
    /// Fetch request templates registered at runtime with
    /// `setFetchRequestTemplate:forName:`.
    runtime_templates: HashMap<String, id>,
}
impl HostObject for NSManagedObjectModelHostObject {}

// MARK: - NSManagedObjectContext

#[derive(Default)]
struct NSManagedObjectContextHostObject {
    /// `NSPersistentStoreCoordinator*`
    persistent_store_coordinator: id,
    /// `NSManagedObjectContext*` — parent context (weak)
    parent_context: id,
    undo_manager: id,
    merge_policy: id,
}
impl HostObject for NSManagedObjectContextHostObject {}

// MARK: - NSFetchedResultsController

#[derive(Default)]
struct NSFetchedResultsControllerHostObject {
    /// `NSFetchRequest*`
    fetch_request: id,
    /// `NSManagedObjectContext*`
    context: id,
    /// `NSString*`
    section_name_key_path: id,
    /// `NSString*`
    cache_name: id,
    results: id,
    sections: id,
    /// `id<NSFetchedResultsControllerDelegate>` — weak
    delegate: id,
}
#[derive(Default)]
struct FetchSection {
    objects: id,
    name: id,
}
impl HostObject for FetchSection {}

impl HostObject for NSFetchedResultsControllerHostObject {}

/// For failure paths only: on success, Cocoa leaves `*error` alone and
/// callers may pass an uninitialized pointer.
fn clear_error_out_parameter(env: &mut crate::Environment, error: MutPtr<id>) {
    if !error.is_null() {
        env.mem.write(error, nil);
    }
}

// MARK: - NSManagedObject

#[derive(Default)]
struct NSManagedObjectHostObject {
    /// `NSEntityDescription*`
    entity: id,
    /// `NSManagedObjectContext*` — weak
    managed_object_context: id,
    /// Stored property values, keyed by model property name.
    values: HashMap<String, id>,
}
impl HostObject for NSManagedObjectHostObject {}

// MARK: - NSEntityDescription

#[derive(Default)]
struct NSEntityDescriptionHostObject {
    /// `NSString*`
    name: id,
    /// `NSString*`
    managed_object_class_name: id,
    /// `NSDictionary<NSString*, NSPropertyDescription*>*`
    properties_by_name: id,
    native_name: String,
    native_class_name: String,
    /// All properties including inherited superentity properties.
    properties: HashMap<String, Property>,
    accessors_installed: bool,
}
impl HostObject for NSEntityDescriptionHostObject {}

// MARK: - NSFetchRequest

#[derive(Default)]
struct NSFetchRequestHostObject {
    /// `NSEntityDescription*`
    entity: id,
    /// `NSString*`
    entity_name: id,
    /// `NSTemplate` substitution variables resolved into property = value.
    template_filters: Vec<(String, id)>,
    /// `NSPredicate*`
    predicate: id,
    /// `NSArray<NSSortDescriptor*>*`
    sort_descriptors: id,
    fetch_limit: u64,
    fetch_offset: u64,
    fetch_batch_size: u64,
    returns_objects_as_faults: bool,
    includes_subentities: bool,
}
impl HostObject for NSFetchRequestHostObject {}

// MARK: - NSPropertyDescription

#[derive(Default)]
struct NSPropertyDescriptionHostObject {
    /// `NSString*`
    name: id,
    optional: bool,
    transient: bool,
    /// `NSDictionary*`
    user_info: id,
    /// NSAttributeType (used by NSAttributeDescription)
    attribute_type: NSInteger,
    /// Default value (used by NSAttributeDescription)
    default_value: id,
    allows_external_binary_data_storage: bool,
}
impl HostObject for NSPropertyDescriptionHostObject {}

// MARK: - NSAttributeDescription

// MARK: - Core Data runtime helpers

#[derive(Clone, Default)]
struct EntitySnapshot {
    name: String,
    class_name: String,
    properties: HashMap<String, Property>,
}

fn is_kind_of(env: &mut crate::Environment, object: id, target_name: &str) -> bool {
    if object == nil {
        return false;
    }
    let mut class = crate::objc::ObjC::read_isa(object, &env.mem);
    for _ in 0..32 {
        if env.objc.try_get_class_name(class) == Some(target_name) {
            return true;
        }
        let next = env.objc.get_superclass(class);
        if next == nil {
            return false;
        }
        class = next;
    }
    false
}

fn setter_name_for(property: &str) -> String {
    let mut chars = property.chars();
    let Some(first) = chars.next() else {
        return "set:".into();
    };
    let upper: String = first.to_uppercase().collect();
    format!("set{}{}:", upper, chars.as_str())
}

fn derive_setter_key(selector: &str) -> Option<String> {
    let middle = selector.strip_prefix("set")?.strip_suffix(':')?;
    let mut chars = middle.chars();
    let first = chars.next()?.to_ascii_lowercase();
    Some(format!("{}{}", first, chars.as_str()))
}

fn entity_snapshot(env: &crate::Environment, entity: id) -> Option<EntitySnapshot> {
    if entity == nil {
        return None;
    }
    let host = env.objc.borrow::<NSEntityDescriptionHostObject>(entity);
    Some(EntitySnapshot {
        name: host.native_name.clone(),
        class_name: host.native_class_name.clone(),
        properties: host.properties.clone(),
    })
}

fn managed_object_entity_snapshot(
    env: &mut crate::Environment,
    object: id,
) -> Option<EntitySnapshot> {
    let entity = env.objc.borrow::<NSManagedObjectHostObject>(object).entity;
    entity_snapshot(env, entity)
}

fn plist_to_object(env: &mut crate::Environment, value: Value, attribute_type: u64) -> id {
    match value {
        Value::Boolean(value) => msg_class![env; NSNumber numberWithBool:value],
        Value::Integer(value) => {
            let value = value.as_signed().unwrap_or(0);
            if attribute_type == 800 {
                let flag = value != 0;
                msg_class![env; NSNumber numberWithBool:flag]
            } else {
                msg_class![env; NSNumber numberWithLongLong:value]
            }
        }
        Value::Real(value) => {
            if attribute_type == 900 {
                msg_class![env; NSDate dateWithTimeIntervalSinceReferenceDate:value]
            } else {
                msg_class![env; NSNumber numberWithDouble:value]
            }
        }
        Value::String(value) => {
            let string = ns_string::from_rust_string(env, value);
            autorelease(env, string);
            string
        }
        Value::Data(bytes) => {
            if bytes.is_empty() {
                msg_class![env; NSData data]
            } else {
                let alloc: crate::mem::MutVoidPtr = env.mem.alloc(bytes.len() as u32);
                let ptr: crate::mem::MutPtr<u8> = alloc.cast();
                env.mem
                    .bytes_at_mut(ptr, bytes.len() as u32)
                    .copy_from_slice(&bytes);
                let length: NSUInteger = bytes.len() as NSUInteger;
                let const_ptr: ConstVoidPtr = ptr.cast_const().cast();
                let data: id = msg_class![env; NSData dataWithBytes:const_ptr length:length];
                env.mem.free(alloc);
                data
            }
        }
        _ => nil,
    }
}

fn object_to_plist(env: &mut crate::Environment, object: id, attribute_type: u64) -> Option<Value> {
    if object == nil {
        return None;
    }
    if is_kind_of(env, object, "NSNumber") {
        if attribute_type == 800 || attribute_type == 100 {
            let value: bool = msg![env; object boolValue];
            return Some(Value::Boolean(value));
        }
        let type_ptr: ConstPtr<u8> = msg![env; object objCType];
        let code = if type_ptr.is_null() {
            0
        } else {
            env.mem.bytes_at(type_ptr, 1)[0]
        };
        if matches!(code, b'f' | b'd') {
            let value: f64 = msg![env; object doubleValue];
            Some(Value::Real(value))
        } else {
            let value: i64 = msg![env; object longLongValue];
            Some(Value::Integer(value.into()))
        }
    } else if is_kind_of(env, object, "NSString") {
        Some(Value::String(
            ns_string::to_rust_string(env, object).into_owned(),
        ))
    } else if is_kind_of(env, object, "NSData") {
        let length: NSUInteger = msg![env; object length];
        if length == 0 {
            return Some(Value::Data(Vec::new()));
        }
        let bytes: ConstVoidPtr = msg![env; object bytes];
        if bytes.is_null() {
            return None;
        }
        Some(Value::Data(env.mem.bytes_at(bytes.cast(), length).to_vec()))
    } else if attribute_type == 900 || is_kind_of(env, object, "NSDate") {
        let interval: f64 = msg![env; object timeIntervalSinceReferenceDate];
        Some(Value::Real(interval))
    } else {
        None
    }
}

fn managed_object_default_value(env: &mut crate::Environment, property: &Property) -> id {
    if let Some(default) = property.default.clone() {
        let attribute_type = match property.kind {
            PropertyKind::Attribute { attribute_type } => attribute_type,
            _ => 0,
        };
        return plist_to_object(env, default, attribute_type);
    }
    if property.is_to_many() {
        return msg_class![env; NSMutableSet new];
    }
    nil
}

fn managed_object_raw_value(env: &crate::Environment, object: id, key: &str) -> Option<id> {
    env.objc
        .borrow::<NSManagedObjectHostObject>(object)
        .values
        .get(key)
        .copied()
}

fn managed_object_value(env: &mut crate::Environment, object: id, key: &str) -> id {
    if let Some((head, tail)) = key.split_once('.') {
        let target = managed_object_value(env, object, head);
        if target == nil {
            return nil;
        }
        return managed_object_value(env, target, tail);
    }
    if let Some(value) = managed_object_raw_value(env, object, key) {
        return value;
    }
    let Some(entity) = managed_object_entity_snapshot(env, object) else {
        return nil;
    };
    let Some(property) = entity.properties.get(key).cloned() else {
        return nil;
    };
    let value = managed_object_default_value(env, &property);
    if value != nil {
        // The property getter retains the default so it belongs to the object.
        if let Some(default) = property.default {
            let _ = default;
            retain(env, value);
        }
        env.objc
            .borrow_mut::<NSManagedObjectHostObject>(object)
            .values
            .insert(key.to_owned(), value);
    }
    value
}

fn managed_object_set_value(env: &mut crate::Environment, object: id, key: &str, value: id) {
    if value != nil {
        retain(env, value);
    }
    let old = {
        let host = env.objc.borrow_mut::<NSManagedObjectHostObject>(object);
        if value == nil {
            host.values.remove(key).unwrap_or(nil)
        } else {
            host.values.insert(key.to_owned(), value).unwrap_or(nil)
        }
    };
    if old != nil {
        release(env, old);
    }
}

fn array_objects(env: &mut crate::Environment, array: id) -> Vec<id> {
    if array == nil {
        return Vec::new();
    }
    let count: NSUInteger = msg![env; array count];
    let mut objects = Vec::with_capacity(count as usize);
    for i in 0..count {
        let object: id = msg![env; array objectAtIndex:i];
        if object != nil {
            objects.push(object);
        }
    }
    objects
}

fn relationship_objects(env: &mut crate::Environment, value: id) -> Vec<id> {
    if value == nil {
        return Vec::new();
    }
    if is_kind_of(env, value, "NSSet") {
        let array: id = msg![env; value allObjects];
        array_objects(env, array)
    } else if is_kind_of(env, value, "NSArray") {
        array_objects(env, value)
    } else {
        vec![value]
    }
}

fn update_inverse_link(
    env: &mut crate::Environment,
    target: id,
    source: id,
    inverse_name: &str,
    add: bool,
) {
    if target == nil || target == source {
        return;
    }
    let Some(entity) = managed_object_entity_snapshot(env, target) else {
        return;
    };
    let Some(property) = entity.properties.get(inverse_name).cloned() else {
        return;
    };
    let PropertyKind::Relationship {
        to_many: inverse_to_many,
        ..
    } = property.kind
    else {
        return;
    };
    if inverse_to_many {
        let raw = managed_object_raw_value(env, target, inverse_name).unwrap_or(nil);
        let set = if raw == nil || !is_kind_of(env, raw, "NSMutableSet") {
            let new_set: id = if raw == nil {
                msg_class![env; NSMutableSet new]
            } else {
                msg![env; raw mutableCopy]
            };
            managed_object_set_value(env, target, inverse_name, new_set);
            release(env, new_set);
            new_set
        } else {
            raw
        };
        if add {
            () = msg![env; set addObject:source];
        } else {
            () = msg![env; set removeObject:source];
        }
    } else {
        let current = managed_object_raw_value(env, target, inverse_name).unwrap_or(nil);
        if add {
            managed_object_set_value(env, target, inverse_name, source);
        } else if current == source {
            managed_object_set_value(env, target, inverse_name, nil);
        }
    }
}

fn managed_object_set_key_value(env: &mut crate::Environment, object: id, key: &str, value: id) {
    let relationship = managed_object_entity_snapshot(env, object).and_then(|entity| {
        entity.properties.get(key).and_then(|property| {
            if let PropertyKind::Relationship {
                to_many, inverse, ..
            } = &property.kind
            {
                Some((*to_many, inverse.clone()))
            } else {
                None
            }
        })
    });
    let Some((to_many, inverse)) = relationship else {
        managed_object_set_value(env, object, key, value);
        return;
    };
    let old_raw = managed_object_raw_value(env, object, key).unwrap_or(nil);
    if let Some(inverse) = inverse.as_deref() {
        for target in relationship_objects(env, old_raw) {
            update_inverse_link(env, target, object, inverse, false);
        }
    }
    let new_value = if to_many {
        let new_set: id = msg_class![env; NSMutableSet set];
        for target in relationship_objects(env, value) {
            () = msg![env; new_set addObject:target];
        }
        new_set
    } else {
        value
    };
    managed_object_set_value(env, object, key, new_value);
    if let Some(inverse) = inverse.as_deref() {
        for target in relationship_objects(env, new_value) {
            update_inverse_link(env, target, object, inverse, true);
        }
    }
}

fn managed_getter(env: &mut crate::Environment, this: id, cmd: SEL) -> id {
    let key = cmd.as_str(&env.mem).to_owned();
    managed_object_value(env, this, &key)
}

fn managed_setter(env: &mut crate::Environment, this: id, cmd: SEL, value: id) {
    let selector = cmd.as_str(&env.mem).to_owned();
    if selector == "setName:" && value != nil {
        let name = ns_string::to_rust_string(env, value).into_owned();
        log!("Core Data setName object={:?} name={}", this, name);
    }
    let key = managed_object_entity_snapshot(env, this)
        .and_then(|entity| {
            entity
                .properties
                .values()
                .find(|property| setter_name_for(&property.name) == selector)
                .map(|property| property.name.clone())
        })
        .or_else(|| derive_setter_key(&selector));
    let Some(key) = key else {
        log!(
            "Core Data: unknown accessor selector {} on {:?}",
            selector,
            this
        );
        return;
    };
    managed_object_set_key_value(env, this, &key, value);
}

fn managed_to_many_mutate(
    env: &mut crate::Environment,
    this: id,
    cmd: SEL,
    value: id,
    add: bool,
    is_set: bool,
) {
    let selector = cmd.as_str(&env.mem).to_owned();
    let prefix = if add { "add" } else { "remove" };
    let suffix = if is_set { ":" } else { "Object:" };
    let derived = selector
        .strip_prefix(prefix)
        .and_then(|s| s.strip_suffix(suffix))
        .and_then(|middle| {
            let mut chars = middle.chars();
            let first = chars.next()?.to_ascii_lowercase();
            Some(format!("{}{}", first, chars.as_str()))
        });
    let entity = managed_object_entity_snapshot(env, this);
    let key = entity
        .as_ref()
        .and_then(|e| {
            e.properties
                .values()
                .find(|p| {
                    let mut chars = p.name.chars();
                    let Some(first) = chars.next() else {
                        return false;
                    };
                    let cap: String = first.to_uppercase().collect();
                    format!("{prefix}{cap}{}{suffix}", chars.as_str()) == selector
                })
                .map(|p| p.name.clone())
        })
        .or(derived);
    let Some(key) = key else {
        log!(
            "Core Data: unknown to-many mutator selector {} on {:?}",
            selector,
            this
        );
        return;
    };
    let inverse = entity.and_then(|e| {
        e.properties.get(&key).and_then(|p| {
            if let PropertyKind::Relationship { inverse, .. } = &p.kind {
                inverse.clone()
            } else {
                None
            }
        })
    });
    let raw = managed_object_raw_value(env, this, &key).unwrap_or(nil);
    let set = if raw == nil || !is_kind_of(env, raw, "NSMutableSet") {
        let new_set: id = if raw == nil {
            msg_class![env; NSMutableSet new]
        } else {
            msg![env; raw mutableCopy]
        };
        managed_object_set_value(env, this, &key, new_set);
        release(env, new_set);
        new_set
    } else {
        raw
    };
    let targets = if is_set {
        relationship_objects(env, value)
    } else if value != nil {
        vec![value]
    } else {
        Vec::new()
    };
    for target in targets {
        if add {
            () = msg![env; set addObject:target];
        } else {
            () = msg![env; set removeObject:target];
        }
        if let Some(inv) = inverse.as_deref() {
            update_inverse_link(env, target, this, inv, add);
        }
    }
}

fn managed_add_object(env: &mut crate::Environment, this: id, cmd: SEL, value: id) {
    managed_to_many_mutate(env, this, cmd, value, true, false);
}
fn managed_remove_object(env: &mut crate::Environment, this: id, cmd: SEL, value: id) {
    managed_to_many_mutate(env, this, cmd, value, false, false);
}
fn managed_add_set(env: &mut crate::Environment, this: id, cmd: SEL, values: id) {
    managed_to_many_mutate(env, this, cmd, values, true, true);
}
fn managed_remove_set(env: &mut crate::Environment, this: id, cmd: SEL, values: id) {
    managed_to_many_mutate(env, this, cmd, values, false, true);
}

static MANAGED_GETTER: fn(&mut crate::Environment, id, SEL) -> id = managed_getter;
static MANAGED_SETTER: fn(&mut crate::Environment, id, SEL, id) = managed_setter;
static MANAGED_ADD_OBJECT: fn(&mut crate::Environment, id, SEL, id) = managed_add_object;
static MANAGED_REMOVE_OBJECT: fn(&mut crate::Environment, id, SEL, id) = managed_remove_object;
static MANAGED_ADD_SET: fn(&mut crate::Environment, id, SEL, id) = managed_add_set;
static MANAGED_REMOVE_SET: fn(&mut crate::Environment, id, SEL, id) = managed_remove_set;

fn install_entity_accessors(env: &mut crate::Environment, entity: id) {
    let (class_name, properties, already) = {
        if entity == nil {
            return;
        }
        let host = env.objc.borrow::<NSEntityDescriptionHostObject>(entity);
        (
            host.native_class_name.clone(),
            host.properties.clone(),
            host.accessors_installed,
        )
    };
    if already {
        return;
    }
    let Some(class) = env.objc.try_get_known_class(&class_name, &mut env.mem) else {
        return;
    };
    for property in properties.values() {
        let getter = env
            .objc
            .register_host_selector(property.name.clone(), &mut env.mem);
        add_host_method_if_absent(env, class, getter, IMP::Host(&MANAGED_GETTER));
        let setter_name = setter_name_for(&property.name);
        let setter = env.objc.register_host_selector(setter_name, &mut env.mem);
        add_host_method_if_absent(env, class, setter, IMP::Host(&MANAGED_SETTER));
        if matches!(
            property.kind,
            PropertyKind::Relationship { to_many: true, .. }
        ) {
            let mut chars = property.name.chars();
            if let Some(first) = chars.next() {
                let cap: String = first.to_uppercase().collect();
                let rest = chars.as_str();
                for (name, imp) in [
                    (
                        format!("add{cap}{rest}Object:"),
                        IMP::Host(&MANAGED_ADD_OBJECT),
                    ),
                    (
                        format!("remove{cap}{rest}Object:"),
                        IMP::Host(&MANAGED_REMOVE_OBJECT),
                    ),
                    (format!("add{cap}{rest}:"), IMP::Host(&MANAGED_ADD_SET)),
                    (
                        format!("remove{cap}{rest}:"),
                        IMP::Host(&MANAGED_REMOVE_SET),
                    ),
                ] {
                    let sel = env.objc.register_host_selector(name, &mut env.mem);
                    add_host_method_if_absent(env, class, sel, imp);
                }
            }
        }
    }
    env.objc
        .borrow_mut::<NSEntityDescriptionHostObject>(entity)
        .accessors_installed = true;
}

fn entity_description_for_name(env: &mut crate::Environment, model_object: id, name: &str) -> id {
    if model_object == nil {
        return nil;
    }
    let entities = env
        .objc
        .borrow::<NSManagedObjectModelHostObject>(model_object)
        .entities;
    if entities == nil {
        return nil;
    }
    let count: NSUInteger = msg![env; entities count];
    for i in 0..count {
        let entity: id = msg![env; entities objectAtIndex:i];
        if entity == nil {
            continue;
        }
        let matches = env
            .objc
            .borrow::<NSEntityDescriptionHostObject>(entity)
            .native_name
            == name;
        if matches {
            return entity;
        }
    }
    nil
}

fn model_for_context(env: &mut crate::Environment, context: id) -> id {
    if context == nil {
        return nil;
    }
    let coordinator = env
        .objc
        .borrow::<NSManagedObjectContextHostObject>(context)
        .persistent_store_coordinator;
    if coordinator == nil {
        return nil;
    }
    env.objc
        .borrow::<NSPersistentStoreCoordinatorHostObject>(coordinator)
        .managed_object_model
}

fn coordinator_for_context(env: &crate::Environment, context: id) -> id {
    if context == nil {
        return nil;
    }
    env.objc
        .borrow::<NSManagedObjectContextHostObject>(context)
        .persistent_store_coordinator
}

fn first_store_url(env: &mut crate::Environment, coordinator: id) -> id {
    if coordinator == nil {
        return nil;
    }
    let stores = env
        .objc
        .borrow::<NSPersistentStoreCoordinatorHostObject>(coordinator)
        .persistent_stores;
    if stores == nil {
        return nil;
    }
    let count: NSUInteger = msg![env; stores count];
    if count == 0 {
        return nil;
    }
    let store: id = msg![env; stores objectAtIndex:0u32];
    if store == nil {
        return nil;
    }
    msg![env; store URL]
}

fn read_plist_file(env: &mut crate::Environment, path: &str) -> Option<Value> {
    let bytes = env.fs.read(GuestPath::new(path)).ok()?;
    Value::from_reader(Cursor::new(bytes)).ok()
}

fn load_model_from_bundle(env: &mut crate::Environment, bundle: id) -> Option<Model> {
    if bundle == nil {
        return None;
    }
    let path: id = msg![env; bundle bundlePath];
    if path == nil {
        return None;
    }
    let root = ns_string::to_rust_string(env, path).into_owned();
    let entries: Vec<String> = env
        .fs
        .enumerate_recursive(GuestPath::new(&root))
        .ok()?
        .into_iter()
        .map(|entry| entry.as_str().to_owned())
        .collect();
    let mut model = Model::default();
    let mut found = false;
    let mut seen_momd = Vec::<String>::new();
    for relative in &entries {
        let Some((directory, filename)) = relative.rsplit_once('/') else {
            continue;
        };
        if filename != "VersionInfo.plist" || !directory.ends_with(".momd") {
            continue;
        }
        if seen_momd.iter().any(|seen| seen == directory) {
            continue;
        }
        seen_momd.push(directory.to_owned());
        let directory_path = format!("{root}/{directory}");
        let version_file = format!("{directory_path}/VersionInfo.plist");
        let version_name = read_plist_file(env, &version_file).and_then(|value| {
            value
                .as_dictionary()?
                .get("NSManagedObjectModel_CurrentVersionName")?
                .as_string()
                .map(str::to_owned)
        });
        let mut loaded = None;
        if let Some(version_name) = version_name {
            let candidate = format!("{directory_path}/{version_name}.mom");
            if let Ok(bytes) = env.fs.read(GuestPath::new(&candidate)) {
                loaded = Model::parse(&bytes);
            }
        }
        if loaded.is_none() {
            let mut candidates: Vec<&String> = entries
                .iter()
                .filter(|entry| {
                    entry
                        .rsplit_once('/')
                        .map(|(dir, file)| dir == directory && file.ends_with(".mom"))
                        .unwrap_or(false)
                })
                .collect();
            candidates.sort();
            for candidate in candidates {
                let path = format!("{root}/{candidate}");
                if let Ok(bytes) = env.fs.read(GuestPath::new(&path)) {
                    if let Some(parsed) = Model::parse(&bytes) {
                        loaded = Some(parsed);
                        break;
                    }
                }
            }
        }
        if let Some(parsed) = loaded {
            model.merge(parsed);
            found = true;
        }
    }
    // Models stored directly in the bundle (not in a .momd directory).
    for relative in &entries {
        if relative.contains(".momd/") || !relative.ends_with(".mom") {
            continue;
        }
        let path = format!("{root}/{relative}");
        if let Ok(bytes) = env.fs.read(GuestPath::new(&path)) {
            if let Some(parsed) = Model::parse(&bytes) {
                model.merge(parsed);
                found = true;
            }
        }
    }
    if found {
        Some(model)
    } else {
        None
    }
}

fn create_entity_description(env: &mut crate::Environment, model: &Model, name: &str) -> id {
    let Some(entity) = model.entities.get(name) else {
        return nil;
    };
    let properties = model.all_properties(name);
    let name_object = ns_string::from_rust_string(env, name.to_owned());
    let class_object = ns_string::from_rust_string(env, entity.class.clone());
    let description: id = msg_class![env; NSEntityDescription alloc];
    let props_dictionary: id;
    {
        let host = env
            .objc
            .borrow_mut::<NSEntityDescriptionHostObject>(description);
        host.name = name_object;
        host.managed_object_class_name = class_object;
        host.native_name = name.to_owned();
        host.native_class_name = entity.class.clone();
        host.properties = properties.clone();
        props_dictionary = host.properties_by_name;
    }
    for (property_name, property) in &properties {
        let key = ns_string::from_rust_string(env, property_name.clone());
        let (description_object, is_attribute) = match property.kind {
            PropertyKind::Relationship { to_many, .. } => {
                let object: id = msg_class![env; NSRelationshipDescription alloc];
                () = msg![env; object setName:key];
                let max_count: NSUInteger = if to_many { 0 } else { 1 };
                () = msg![env; object setMaxCount:max_count];
                (object, false)
            }
            PropertyKind::Attribute { attribute_type } => {
                let object: id = msg_class![env; NSAttributeDescription alloc];
                () = msg![env; object setName:key];
                let attr_type: NSInteger = attribute_type as NSInteger;
                () = msg![env; object setAttributeType:attr_type];
                if let Some(default) = property.default.clone() {
                    let value = plist_to_object(env, default, attribute_type);
                    if value != nil {
                        () = msg![env; object setDefaultValue:value];
                    }
                }
                (object, true)
            }
            PropertyKind::Other => {
                let object: id = msg_class![env; NSPropertyDescription alloc];
                () = msg![env; object setName:key];
                (object, true)
            }
        };
        let _ = is_attribute;
        () = msg![env; props_dictionary setObject:description_object forKey:key];
        release(env, description_object);
        release(env, key);
    }
    description
}

fn set_model(env: &mut crate::Environment, model_object: id, model: Model) {
    let old_entities = env
        .objc
        .borrow::<NSManagedObjectModelHostObject>(model_object)
        .entities;
    if old_entities != nil {
        release(env, old_entities);
    }
    let entities: id = msg_class![env; NSMutableArray array];
    let mut names: Vec<&String> = model.entities.keys().collect();
    names.sort();
    for name in names {
        let description = create_entity_description(env, &model, name);
        if description != nil {
            () = msg![env; entities addObject:description];
            release(env, description);
        }
    }
    retain(env, entities);
    let host = env
        .objc
        .borrow_mut::<NSManagedObjectModelHostObject>(model_object);
    host.entities = entities;
    host.model = Some(model);
}

fn new_managed_object(env: &mut crate::Environment, entity: id, context: id) -> id {
    install_entity_accessors(env, entity);
    let class_name = env
        .objc
        .borrow::<NSEntityDescriptionHostObject>(entity)
        .native_class_name
        .clone();
    let class = env
        .objc
        .try_get_known_class(&class_name, &mut env.mem)
        .unwrap_or_else(|| env.objc.get_known_class("NSManagedObject", &mut env.mem));
    let object: id = msg![env; class alloc];
    msg![env; object initWithEntity:entity insertIntoManagedObjectContext:context]
}

fn ensure_store_loaded(env: &mut crate::Environment, context: id) -> id {
    let coordinator = coordinator_for_context(env, context);
    if coordinator == nil {
        return nil;
    }
    let already_loaded = env
        .objc
        .borrow::<NSPersistentStoreCoordinatorHostObject>(coordinator)
        .loaded;
    if already_loaded {
        return coordinator;
    }
    env.objc
        .borrow_mut::<NSPersistentStoreCoordinatorHostObject>(coordinator)
        .loaded = true;
    let url = first_store_url(env, coordinator);
    if url == nil {
        log!("Core Data snapshot: store URL is nil");
        return coordinator;
    }
    let records = match core_data_store::load(env, url) {
        Ok(records) => records,
        Err(error) => {
            log!("Core Data: failed to load snapshot: {}", error);
            Vec::new()
        }
    };
    log!(
        "Core Data snapshot: loaded {} records (url={:?})",
        records.len(),
        url
    );
    if records.is_empty() {
        return coordinator;
    }
    let model_object = env
        .objc
        .borrow::<NSPersistentStoreCoordinatorHostObject>(coordinator)
        .managed_object_model;
    let mut loaded_objects = Vec::with_capacity(records.len());
    let mut pending_relationships = Vec::new();
    for record in records {
        let entity = entity_description_for_name(env, model_object, &record.entity);
        if entity == nil {
            log!(
                "Core Data: snapshot entity {} has no description",
                record.entity
            );
            continue;
        }
        let properties = env
            .objc
            .borrow::<NSEntityDescriptionHostObject>(entity)
            .properties
            .clone();
        let object = new_managed_object(env, entity, nil);
        if object == nil {
            continue;
        }
        env.objc
            .borrow_mut::<NSManagedObjectHostObject>(object)
            .managed_object_context = context;
        for (key, value) in record.fields {
            let attribute_type = properties
                .get(&key)
                .and_then(|property| match property.kind {
                    PropertyKind::Attribute { attribute_type } => Some(attribute_type),
                    _ => None,
                })
                .unwrap_or(0);
            let guest_value = plist_to_object(env, value, attribute_type);
            if guest_value != nil {
                retain(env, guest_value);
                env.objc
                    .borrow_mut::<NSManagedObjectHostObject>(object)
                    .values
                    .insert(key, guest_value);
            }
        }
        loaded_objects.push(object);
        pending_relationships.push((object, properties, record.relationships));
    }
    for (object, properties, relationships) in pending_relationships {
        for (key, value) in relationships {
            let Some(property) = properties.get(&key).cloned() else {
                continue;
            };
            let PropertyKind::Relationship { to_many, .. } = property.kind else {
                continue;
            };
            if to_many {
                let set: id = msg_class![env; NSMutableSet new];
                if let Some(indices) = value.as_array() {
                    for index in indices {
                        let target = index
                            .as_unsigned_integer()
                            .and_then(|index| loaded_objects.get(index as usize).copied())
                            .unwrap_or(nil);
                        if target != nil {
                            () = msg![env; set addObject:target];
                        }
                    }
                }
                managed_object_set_value(env, object, &key, set);
                release(env, set);
            } else if let Some(index) = value.as_unsigned_integer() {
                if let Some(target) = loaded_objects.get(index as usize).copied() {
                    if target != nil {
                        managed_object_set_value(env, object, &key, target);
                    }
                }
            }
        }
    }
    let loaded_with_models: Vec<(id, String)> = loaded_objects
        .into_iter()
        .map(|object| {
            let entity = env.objc.borrow::<NSManagedObjectHostObject>(object).entity;
            let name = if entity != nil {
                env.objc
                    .borrow::<NSEntityDescriptionHostObject>(entity)
                    .native_name
                    .clone()
            } else {
                String::new()
            };
            (object, name)
        })
        .collect();
    {
        let host = env
            .objc
            .borrow_mut::<NSPersistentStoreCoordinatorHostObject>(coordinator);
        for (object, name) in loaded_with_models {
            host.records.push(object);
            host.record_set.insert(object);
            host.records_by_entity.entry(name).or_default().push(object);
        }
    }
    coordinator
}

fn serialize_managed_object(
    env: &mut crate::Environment,
    object: id,
) -> Option<(String, Dictionary, HashMap<String, Property>)> {
    let entity = managed_object_entity_snapshot(env, object)?;
    let mut fields = Dictionary::new();
    for (name, property) in &entity.properties {
        let PropertyKind::Attribute { attribute_type } = property.kind else {
            continue;
        };
        let Some(value) = managed_object_raw_value(env, object, name) else {
            continue;
        };
        if value == nil {
            continue;
        }
        if let Some(plist_value) = object_to_plist(env, value, attribute_type) {
            fields.insert(name.clone(), plist_value);
        }
    }
    Some((entity.name, fields, entity.properties))
}

fn context_fetch_objects(env: &mut crate::Environment, context: id, request: id) -> id {
    let coordinator = ensure_store_loaded(env, context);
    if coordinator == nil || request == nil {
        return msg_class![env; NSArray array];
    }
    let (entity_name_source, filters, limit, offset) = {
        let host = env.objc.borrow::<NSFetchRequestHostObject>(request);
        let entity_name_source = if host.entity_name != nil {
            Some((true, host.entity_name))
        } else if host.entity != nil {
            Some((false, host.entity))
        } else {
            None
        };
        (
            entity_name_source,
            host.template_filters.clone(),
            host.fetch_limit as usize,
            host.fetch_offset as usize,
        )
    };
    let entity_name = match entity_name_source {
        Some((true, entity_name_id)) => {
            Some(ns_string::to_rust_string(env, entity_name_id).into_owned())
        }
        Some((false, entity)) => Some(
            env.objc
                .borrow::<NSEntityDescriptionHostObject>(entity)
                .native_name
                .clone(),
        ),
        None => None,
    };
    if entity_name.is_none() {
        log!("Core Data fetch without entity: refusing to return all records");
        return msg_class![env; NSArray array];
    }
    let entity_family: Option<Vec<String>> = entity_name.as_ref().map(|name| {
        let model_object = env
            .objc
            .borrow::<NSPersistentStoreCoordinatorHostObject>(coordinator)
            .managed_object_model;
        if model_object == nil {
            return vec![name.clone()];
        }
        env.objc
            .borrow::<NSManagedObjectModelHostObject>(model_object)
            .model
            .as_ref()
            .map(|model| model.entity_family(name))
            .unwrap_or_else(|| vec![name.clone()])
    });
    let records = {
        let host = env
            .objc
            .borrow::<NSPersistentStoreCoordinatorHostObject>(coordinator);
        if let Some(entity_family) = &entity_family {
            let mut candidates = Vec::new();
            for name in entity_family {
                if let Some(objects) = host.records_by_entity.get(name) {
                    candidates.extend(objects.iter().copied());
                }
            }
            candidates
        } else {
            host.records.clone()
        }
    };
    let mut matched_objects = Vec::new();
    for object in records {
        if object == nil {
            continue;
        }
        let mut matches = true;
        for (property, expected) in &filters {
            let actual = managed_object_value(env, object, property);
            let equal = if actual == nil && *expected == nil {
                true
            } else if actual == nil {
                is_kind_of(env, *expected, "NSString")
                    && ns_string::to_rust_string(env, *expected).is_empty()
            } else if *expected == nil {
                false
            } else if let Some(equal) = ns_string::host_string_equals(env, actual, *expected) {
                equal
            } else if is_kind_of(env, *expected, "NSString") && is_kind_of(env, actual, "NSNumber")
            {
                let desc: id = msg![env; actual stringValue];
                desc != nil && ns_string::host_string_equals(env, desc, *expected).unwrap_or(false)
            } else if is_kind_of(env, actual, "NSString") && is_kind_of(env, *expected, "NSNumber")
            {
                let expected_value = *expected;
                let desc: id = msg![env; expected_value stringValue];
                desc != nil && ns_string::host_string_equals(env, actual, desc).unwrap_or(false)
            } else {
                let expected_value = *expected;
                let equal: bool = msg![env; actual isEqual:expected_value];
                equal
            };
            if !equal {
                matches = false;
                break;
            }
        }
        if matches {
            matched_objects.push(object);
        }
    }
    let matched_count = matched_objects.len();
    if matches!(
        entity_name.as_deref(),
        Some("BSManagedShip" | "BSManagedUnit")
    ) && (matched_count < 50 || matched_count > 500)
    {
        log!(
            "Core Data fetch entity={:?} matched={} filters={}",
            entity_name,
            matched_count,
            filters.len()
        );
    }
    if matched_objects.len() > 500 {
        log!(
            "Core Data fetch large: entity={:?} matched={} filters={}",
            entity_name,
            matched_objects.len(),
            filters.len()
        );
    }
    let mut objects: Vec<id> = matched_objects.into_iter().skip(offset).collect();
    if limit > 0 && objects.len() > limit {
        objects.truncate(limit);
    }
    let result: id = msg_class![env; NSMutableArray array];
    for object in objects {
        () = msg![env; result addObject:object];
    }
    result
}

fn save_context(env: &mut crate::Environment, context: id) -> Result<(), String> {
    let coordinator = ensure_store_loaded(env, context);
    if coordinator == nil {
        return Ok(());
    }
    let url = first_store_url(env, coordinator);
    if url == nil {
        return Ok(());
    }
    let objects = env
        .objc
        .borrow::<NSPersistentStoreCoordinatorHostObject>(coordinator)
        .records
        .clone();
    log!(
        "Core Data save: context={:?} coordinator={:?} {} records",
        context,
        coordinator,
        objects.len()
    );
    let mut serialized = Vec::with_capacity(objects.len());
    for object in objects {
        if let Some((entity, fields, properties)) = serialize_managed_object(env, object) {
            serialized.push((object, entity, fields, properties));
        }
    }
    let index_of: HashMap<id, usize> = serialized
        .iter()
        .enumerate()
        .map(|(index, (object, ..))| (*object, index))
        .collect();
    let mut records = Vec::with_capacity(serialized.len());
    for (object, entity, fields, properties) in serialized {
        let mut relationships = Dictionary::new();
        for (name, property) in &properties {
            let PropertyKind::Relationship { to_many, .. } = property.kind else {
                continue;
            };
            let Some(value) = managed_object_raw_value(env, object, name) else {
                continue;
            };
            if value == nil {
                continue;
            }
            if to_many {
                let indices: Vec<Value> = relationship_objects(env, value)
                    .into_iter()
                    .filter_map(|target| {
                        index_of
                            .get(&target)
                            .map(|index| Value::Integer((*index as u64).into()))
                    })
                    .collect();
                if !indices.is_empty() {
                    relationships.insert(name.clone(), Value::Array(indices));
                }
            } else if let Some(index) = index_of.get(&value) {
                relationships.insert(name.clone(), Value::Integer((*index as u64).into()));
            }
        }
        records.push(core_data_store::Record {
            entity,
            fields,
            relationships,
        });
    }
    core_data_store::save(env, url, &records)
}

// Apple Core Data — exported `NSString * const` identifiers used as
// store-type tags, error-domain names, store-option keys, notification
// names, and `userInfo` dictionary keys. The literal values must match
// the system's, because apps compare them with `isEqualToString:` and
// `CFStringCompare()` (e.g. `[type isEqualToString:NSSQLiteStoreType]`
// to pick a SQLite store, or `[error.domain
// isEqualToString:NSSQLiteErrorDomain]` to filter SQL errors).
//
// Reference: Apple Core Data Programming Guide,
// `NSPersistentStoreCoordinator.h` and `NSManagedObjectContext.h`.
pub const CONSTANTS: ConstantExports = &[
    // Store-type identifiers
    ("_NSSQLiteStoreType", HostConstant::NSString("SQLite")),
    ("_NSXMLStoreType", HostConstant::NSString("XML")),
    ("_NSBinaryStoreType", HostConstant::NSString("Binary")),
    ("_NSInMemoryStoreType", HostConstant::NSString("InMemory")),
    // Error domain
    (
        "_NSSQLiteErrorDomain",
        HostConstant::NSString("NSSQLiteErrorDomain"),
    ),
    // NSError userInfo keys
    (
        "_NSDetailedErrorsKey",
        HostConstant::NSString("NSDetailedErrorsKey"),
    ),
    (
        "_NSValidationObjectErrorKey",
        HostConstant::NSString("NSValidationObjectErrorKey"),
    ),
    (
        "_NSValidationKeyErrorKey",
        HostConstant::NSString("NSValidationKeyErrorKey"),
    ),
    (
        "_NSValidationPredicateErrorKey",
        HostConstant::NSString("NSValidationPredicateErrorKey"),
    ),
    (
        "_NSValidationValueErrorKey",
        HostConstant::NSString("NSValidationValueErrorKey"),
    ),
    (
        "_NSAffectedStoresErrorKey",
        HostConstant::NSString("NSAffectedStoresErrorKey"),
    ),
    (
        "_NSAffectedObjectsErrorKey",
        HostConstant::NSString("NSAffectedObjectsErrorKey"),
    ),
    (
        "_NSPersistentStoreSaveConflictsErrorKey",
        HostConstant::NSString("NSPersistentStoreSaveConflictsErrorKey"),
    ),
    // Persistent-store option keys
    (
        "_NSReadOnlyPersistentStoreOption",
        HostConstant::NSString("NSReadOnlyPersistentStoreOption"),
    ),
    (
        "_NSPersistentStoreTimeoutOption",
        HostConstant::NSString("NSPersistentStoreTimeoutOption"),
    ),
    (
        "_NSSQLitePragmasOption",
        HostConstant::NSString("NSSQLitePragmasOption"),
    ),
    (
        "_NSSQLiteAnalyzeOption",
        HostConstant::NSString("NSSQLiteAnalyzeOption"),
    ),
    (
        "_NSSQLiteManualVacuumOption",
        HostConstant::NSString("NSSQLiteManualVacuumOption"),
    ),
    (
        "_NSIgnorePersistentStoreVersioningOption",
        HostConstant::NSString("NSIgnorePersistentStoreVersioningOption"),
    ),
    (
        "_NSMigratePersistentStoresAutomaticallyOption",
        HostConstant::NSString("NSMigratePersistentStoresAutomaticallyOption"),
    ),
    (
        "_NSInferMappingModelAutomaticallyOption",
        HostConstant::NSString("NSInferMappingModelAutomaticallyOption"),
    ),
    (
        "_NSStoreUUIDInMetadataKey",
        HostConstant::NSString("NSStoreUUID"),
    ),
    ("_NSStoreTypeKey", HostConstant::NSString("NSStoreType")),
    (
        "_NSStoreModelVersionHashesKey",
        HostConstant::NSString("NSStoreModelVersionHashes"),
    ),
    (
        "_NSStoreModelVersionIdentifiersKey",
        HostConstant::NSString("NSStoreModelVersionIdentifiers"),
    ),
    (
        "_NSPersistentStoreOSCompatibility",
        HostConstant::NSString("NSPersistentStoreOSCompatibility"),
    ),
    // Merge-policy singletons. On real iOS these are `id`
    // (NSMergePolicy*) constants. We expose unique non-NULL slots so
    // identity comparisons (`policy == NSOverwriteMergePolicy`) work.
    // The stub NSManagedObjectContext accepts any non-NULL id as the
    // mergePolicy.
    ("_NSErrorMergePolicy", HostConstant::NullPtr),
    (
        "_NSMergeByPropertyStoreTrumpMergePolicy",
        HostConstant::NullPtr,
    ),
    (
        "_NSMergeByPropertyObjectTrumpMergePolicy",
        HostConstant::NullPtr,
    ),
    ("_NSOverwriteMergePolicy", HostConstant::NullPtr),
    ("_NSRollbackMergePolicy", HostConstant::NullPtr),
    // Notification names
    (
        "_NSManagedObjectContextDidSaveNotification",
        HostConstant::NSString("NSManagedObjectContextDidSaveNotification"),
    ),
    (
        "_NSManagedObjectContextWillSaveNotification",
        HostConstant::NSString("NSManagedObjectContextWillSaveNotification"),
    ),
    (
        "_NSManagedObjectContextObjectsDidChangeNotification",
        HostConstant::NSString("NSManagedObjectContextObjectsDidChangeNotification"),
    ),
    (
        "_NSPersistentStoreCoordinatorStoresDidChangeNotification",
        HostConstant::NSString("NSPersistentStoreCoordinatorStoresDidChangeNotification"),
    ),
    (
        "_NSPersistentStoreCoordinatorStoresWillChangeNotification",
        HostConstant::NSString("NSPersistentStoreCoordinatorStoresWillChangeNotification"),
    ),
    (
        "_NSPersistentStoreCoordinatorWillRemoveStoreNotification",
        HostConstant::NSString("NSPersistentStoreCoordinatorWillRemoveStoreNotification"),
    ),
    (
        "_NSPersistentStoreDidImportUbiquitousContentChangesNotification",
        HostConstant::NSString("NSPersistentStoreDidImportUbiquitousContentChangesNotification"),
    ),
    // Notification userInfo keys
    ("_NSInsertedObjectsKey", HostConstant::NSString("inserted")),
    ("_NSUpdatedObjectsKey", HostConstant::NSString("updated")),
    ("_NSDeletedObjectsKey", HostConstant::NSString("deleted")),
    (
        "_NSRefreshedObjectsKey",
        HostConstant::NSString("refreshed"),
    ),
    (
        "_NSInvalidatedObjectsKey",
        HostConstant::NSString("invalidated"),
    ),
    (
        "_NSInvalidatedAllObjectsKey",
        HostConstant::NSString("invalidatedAll"),
    ),
    (
        "_NSAddedPersistentStoresKey",
        HostConstant::NSString("NSAddedPersistentStoresKey"),
    ),
    (
        "_NSRemovedPersistentStoresKey",
        HostConstant::NSString("NSRemovedPersistentStoresKey"),
    ),
    (
        "_NSUUIDChangedPersistentStoresKey",
        HostConstant::NSString("NSUUIDChangedPersistentStoresKey"),
    ),
    // Ubiquitous (iCloud) Core Data option keys
    (
        "_NSPersistentStoreUbiquitousContentNameKey",
        HostConstant::NSString("NSPersistentStoreUbiquitousContentNameKey"),
    ),
    (
        "_NSPersistentStoreUbiquitousContentURLKey",
        HostConstant::NSString("NSPersistentStoreUbiquitousContentURLKey"),
    ),
    (
        "_NSPersistentStoreUbiquitousPeerTokenOption",
        HostConstant::NSString("NSPersistentStoreUbiquitousPeerTokenOption"),
    ),
    (
        "_NSPersistentStoreRemoveUbiquitousMetadataOption",
        HostConstant::NSString("NSPersistentStoreRemoveUbiquitousMetadataOption"),
    ),
    (
        "_NSPersistentStoreRebuildFromUbiquitousContentOption",
        HostConstant::NSString("NSPersistentStoreRebuildFromUbiquitousContentOption"),
    ),
];

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

// =========================================================================
// NSPersistentStoreCoordinator
// =========================================================================

@implementation NSPersistentStoreCoordinator: NSObject

+ (id)allocWithZone:(NSZonePtr)_zone {
    let stores = msg_class![env; NSMutableArray new];
    let host_object = Box::new(NSPersistentStoreCoordinatorHostObject {
        managed_object_model: nil,
        persistent_stores: stores,
        records: Vec::new(),
        record_set: HashSet::new(),
        records_by_entity: HashMap::new(),
        loaded: false,
    });
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

+ (id)metadataForPersistentStoreOfType:(id)_store_type // NSString*
                                   URL:(id)_url        // NSURL*
                                 error:(MutPtr<id>)_error {
    clear_error_out_parameter(env, _error);    // NSError**
    log!("NSPersistentStoreCoordinator metadataForPersistentStoreOfType:URL:error: stubbed");
    nil
}

+ (bool)setMetadata:(id)_metadata               // NSDictionary*
    forPersistentStoreOfType:(id)_store_type    // NSString*
                         URL:(id)_url           // NSURL*
                       error:(MutPtr<id>)_error {
    clear_error_out_parameter(env, _error);       // NSError**
    log!("NSPersistentStoreCoordinator setMetadata:forPersistentStoreOfType:URL:error: stubbed");
    false
}

- (id)initWithManagedObjectModel:(id)model { // NSManagedObjectModel*
    retain(env, model);
    env.objc.borrow_mut::<NSPersistentStoreCoordinatorHostObject>(this)
        .managed_object_model = model;
    this
}

- (())dealloc {
    let (model, stores, records) = {
        let host = env.objc.borrow::<NSPersistentStoreCoordinatorHostObject>(this);
        (
            host.managed_object_model,
            host.persistent_stores,
            host.records.clone(),
        )
    };
    for record in records {
        if record != nil {
            release(env, record);
        }
    }
    release(env, model);
    release(env, stores);
    env.objc.dealloc_object(this, &mut env.mem)
}

- (id)managedObjectModel {
    env.objc.borrow::<NSPersistentStoreCoordinatorHostObject>(this).managed_object_model
}

- (id)persistentStores {
    env.objc.borrow::<NSPersistentStoreCoordinatorHostObject>(this).persistent_stores
}

- (id)persistentStoreForURL:(id)url { // NSURL*
    let stores = env.objc.borrow::<NSPersistentStoreCoordinatorHostObject>(this).persistent_stores;
    let count: u32 = msg![env; stores count];
    for i in 0..count {
        let store: id = msg![env; stores objectAtIndex:i];
        let store_url: id = msg![env; store URL];
        let eq: bool = msg![env; store_url isEqual:url];
        if eq { return store; }
    }
    nil
}

- (id)URLForPersistentStore:(id)store { // NSPersistentStore*
    msg![env; store URL]
}

- (bool)setURL:(id)_url                   // NSURL*
    forPersistentStore:(id)_store {       // NSPersistentStore*
    log!("NSPersistentStoreCoordinator setURL:forPersistentStore: stubbed -> false");
    false
}

- (id)addPersistentStoreWithType:(id)store_type     // NSString*
                   configuration:(id)_configuration // NSString*
                              URL:(id)url            // NSURL*
                          options:(id)options        // NSDictionary*
                            error:(MutPtr<id>)_error {
    let type_str = if store_type != nil {
        ns_string::to_rust_string(env, store_type).into_owned()
    } else {
        "<nil>".to_string()
    };
    log!("NSPersistentStoreCoordinator addPersistentStoreWithType:{}", type_str);

    let store: id = msg_class![env; NSPersistentStore alloc];
    let store: id = msg![env; store initWithPersistentStoreCoordinator:this
                                                     configurationName:nil
                                                                   URL:url
                                                               options:options];
    if store != nil && store_type != nil {
        retain(env, store_type);
        let old = std::mem::replace(
            &mut env.objc.borrow_mut::<NSPersistentStoreHostObject>(store).type_,
            store_type,
        );
        if old != nil {
            release(env, old);
        }
    }

    let stores = env
        .objc
        .borrow::<NSPersistentStoreCoordinatorHostObject>(this)
        .persistent_stores;
    () = msg![env; stores addObject:store];
    env.objc
        .borrow_mut::<NSPersistentStoreCoordinatorHostObject>(this)
        .loaded = false;
    release(env, store);

    let count: NSUInteger = msg![env; stores count];
    if count == 0 {
        return nil;
    }
    msg![env; stores objectAtIndex:(count - 1)]
}

- (bool)removePersistentStore:(id)store  // NSPersistentStore*
                        error:(MutPtr<id>)_error {
    let stores = env
        .objc
        .borrow::<NSPersistentStoreCoordinatorHostObject>(this)
        .persistent_stores;
    let records = {
        let host = env
            .objc
            .borrow_mut::<NSPersistentStoreCoordinatorHostObject>(this);
        host.record_set.clear();
        host.records_by_entity.clear();
        std::mem::take(&mut host.records)
    };
    () = msg![env; stores removeObject:store];
    for record in records {
        if record != nil {
            release(env, record);
        }
    }
    env.objc
        .borrow_mut::<NSPersistentStoreCoordinatorHostObject>(this)
        .loaded = false;
    true
}

- (bool)migratePersistentStore:(id)_store  // NSPersistentStore*
                         toURL:(id)_url    // NSURL*
                       options:(id)_opts  // NSDictionary*
                       withType:(id)_type // NSString*
                          error:(MutPtr<id>)_err {
    clear_error_out_parameter(env, _err); // NSError**
    log!("NSPersistentStoreCoordinator migratePersistentStore: stubbed -> false");
    false
}

- (id)metadataForPersistentStore:(id)_store { // NSPersistentStore*
    nil
}

- (())setMetadata:(id)_metadata                 // NSDictionary*
    forPersistentStore:(id)_store {             // NSPersistentStore*
    log!("NSPersistentStoreCoordinator setMetadata:forPersistentStore: stubbed");
}

- (())lock {
    log_dbg!("NSPersistentStoreCoordinator lock: stubbed");
}

- (())unlock {
    log_dbg!("NSPersistentStoreCoordinator unlock: stubbed");
}

- (bool)tryLock {
    true
}

- (id)executeRequest:(id)_request          // NSPersistentStoreRequest*
         withContext:(id)_context          // NSManagedObjectContext*
               error:(MutPtr<id>)_error {
    clear_error_out_parameter(env, _error);         // NSError**
    log!("NSPersistentStoreCoordinator executeRequest:withContext:error: stubbed -> nil");
    nil
}

@end

// =========================================================================
// NSPersistentStore
// =========================================================================

@implementation NSPersistentStore: NSObject

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::new(NSPersistentStoreHostObject {
        type_: nil,
        url: nil,
        options: nil,
        coordinator: nil,
    });
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

- (id)initWithPersistentStoreCoordinator:(id)coordinator // NSPersistentStoreCoordinator*
                       configurationName:(id)_config     // NSString*
                                     URL:(id)url         // NSURL*
                                 options:(id)options {   // NSDictionary*
    // coordinator is weak — no retain.
    env.objc.borrow_mut::<NSPersistentStoreHostObject>(this).coordinator = coordinator;
    retain(env, url);
    retain(env, options);
    env.objc.borrow_mut::<NSPersistentStoreHostObject>(this).url     = url;
    env.objc.borrow_mut::<NSPersistentStoreHostObject>(this).options = options;
    this
}

- (())dealloc {
    let host = env.objc.borrow::<NSPersistentStoreHostObject>(this);
    let (type_, url, options) = (host.type_, host.url, host.options);
    release(env, type_);
    release(env, url);
    release(env, options);
    env.objc.dealloc_object(this, &mut env.mem)
}

- (id)URL {
    env.objc.borrow::<NSPersistentStoreHostObject>(this).url
}

- (id)options {
    env.objc.borrow::<NSPersistentStoreHostObject>(this).options
}

- (id)type {
    env.objc.borrow::<NSPersistentStoreHostObject>(this).type_
}

- (id)persistentStoreCoordinator {
    env.objc.borrow::<NSPersistentStoreHostObject>(this).coordinator
}

- (id)identifier {
    nil
}

- (id)configurationName {
    nil
}

- (bool)isReadOnly {
    false
}

- (())setReadOnly:(bool)_value {
    // Stub.
}

- (id)metadata {
    nil
}

- (())setMetadata:(id)_metadata {
    // Stub.
}

- (bool)didAddToPersistentStoreCoordinator:(id)_coordinator {
    true
}

- (())willRemoveFromPersistentStoreCoordinator:(id)_coordinator {
    // Stub.
}

@end

// =========================================================================
// NSManagedObjectModel
// =========================================================================

@implementation NSManagedObjectModel: NSObject

+ (id)allocWithZone:(NSZonePtr)_zone {
    let entities = msg_class![env; NSMutableArray new];
    let host_object = Box::new(NSManagedObjectModelHostObject {
        entities,
        model: None,
        runtime_templates: HashMap::new(),
    });
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

+ (id)mergedModelFromBundles:(id)bundles { // NSArray<NSBundle*>*
    let mut model = Model::default();
    let mut found = false;
    if bundles == nil {
        let bundle: id = msg_class![env; NSBundle mainBundle];
        if let Some(parsed) = load_model_from_bundle(env, bundle) {
            model.merge(parsed);
            found = true;
        }
    } else {
        let initial_count: NSUInteger = msg![env; bundles count];
        let bundles = if initial_count == 0 {
            let main_bundle: id = msg_class![env; NSBundle mainBundle];
            msg_class![env; NSArray arrayWithObject:main_bundle]
        } else {
            bundles
        };
        let count: NSUInteger = msg![env; bundles count];
        for i in 0..count {
            let bundle: id = msg![env; bundles objectAtIndex:i];
            if let Some(parsed) = load_model_from_bundle(env, bundle) {
                model.merge(parsed);
                found = true;
            }
        }
    }
    let model_object: id = msg_class![env; NSManagedObjectModel alloc];
    if found {
        set_model(env, model_object, model);
        log!(
            "NSManagedObjectModel loaded {} entities, {} fetch templates",
            env.objc
                .borrow::<NSManagedObjectModelHostObject>(model_object)
                .model
                .as_ref()
                .map(|m| m.entities.len())
                .unwrap_or(0),
            env.objc
                .borrow::<NSManagedObjectModelHostObject>(model_object)
                .model
                .as_ref()
                .map(|m| m.templates.len())
                .unwrap_or(0)
        );
    } else {
        log!("NSManagedObjectModel mergedModelFromBundles: no .mom/.momd found");
    }
    autorelease(env, model_object);
    model_object
}

+ (id)modelByMergingModels:(id)models { // NSArray<NSManagedObjectModel*>*
    let mut model = Model::default();
    if models != nil {
        let count: NSUInteger = msg![env; models count];
        for i in 0..count {
            let source: id = msg![env; models objectAtIndex:i];
            if source != nil {
                if let Some(parsed) = env
                    .objc
                    .borrow::<NSManagedObjectModelHostObject>(source)
                    .model
                    .clone()
                {
                    model.merge(parsed);
                }
            }
        }
    }
    let model_object: id = msg_class![env; NSManagedObjectModel alloc];
    set_model(env, model_object, model);
    autorelease(env, model_object);
    model_object
}

- (id)init {
    this
}

- (id)initWithContentsOfURL:(id)url { // NSURL*
    if url == nil {
        return this;
    }
    let is_file: bool = msg![env; url isFileURL];
    if is_file {
        let path: id = msg![env; url path];
        if path != nil {
            let path = ns_string::to_rust_string(env, path).into_owned();
            if let Ok(bytes) = env.fs.read(GuestPath::new(&path)) {
                if let Some(model) = Model::parse(&bytes) {
                    set_model(env, this, model);
                }
            }
        }
    }
    this
}

- (())dealloc {
    let entities = env.objc.borrow::<NSManagedObjectModelHostObject>(this).entities;
    release(env, entities);
    env.objc.dealloc_object(this, &mut env.mem)
}

- (id)entities {
    env.objc.borrow::<NSManagedObjectModelHostObject>(this).entities
}

- (())setEntities:(id)entities {
    let old = env.objc.borrow::<NSManagedObjectModelHostObject>(this).entities;
    release(env, old);
    retain(env, entities);
    env.objc.borrow_mut::<NSManagedObjectModelHostObject>(this).entities = entities;
}

- (id)entitiesByName {
    let entities = env.objc.borrow::<NSManagedObjectModelHostObject>(this).entities;
    let dictionary: id = msg_class![env; NSMutableDictionary dictionary];
    if entities != nil {
        let count: NSUInteger = msg![env; entities count];
        for i in 0..count {
            let entity: id = msg![env; entities objectAtIndex:i];
            if entity == nil {
                continue;
            }
            let (name, native_name) = {
                let host = env.objc.borrow::<NSEntityDescriptionHostObject>(entity);
                (host.name, host.native_name.clone())
            };
            let _ = native_name;
            if name != nil {
                () = msg![env; dictionary setObject:entity forKey:name];
            }
        }
    }
    autorelease(env, dictionary);
    dictionary
}

- (id)configurations {
    msg_class![env; NSArray new]
}

- (id)entitiesForConfiguration:(id)_configuration {
    msg_class![env; NSArray new]
}

- (bool)isConfiguration:(id)_configuration
    compatibleWithStoreMetadata:(id)_metadata {
    true
}

- (id)fetchRequestFromTemplateWithName:(id)name substitutionVariables:(id)variables {
    let runtime_name = if name != nil { Some(ns_string::to_rust_string(env, name).into_owned()) } else { None };
    let runtime_template: id = if let Some(name) = &runtime_name {
        env.objc
            .borrow::<NSManagedObjectModelHostObject>(this)
            .runtime_templates
            .get(name)
            .copied()
            .unwrap_or(nil)
    } else {
        nil
    };
    if runtime_template != nil {
        let req: id = msg_class![env; NSFetchRequest new];
        autorelease(env, req);
        let (entity, entity_name, predicate, sort, limit, offset, batch, as_faults, subentities) = {
            let host = env.objc.borrow::<NSFetchRequestHostObject>(runtime_template);
            (host.entity, host.entity_name, host.predicate, host.sort_descriptors, host.fetch_limit, host.fetch_offset, host.fetch_batch_size, host.returns_objects_as_faults, host.includes_subentities)
        };
        let predicate = if predicate != nil && variables != nil {
            let substituted: id = msg![env; predicate predicateWithSubstitutionVariables:variables];
            substituted
        } else {
            predicate
        };
        retain(env, entity);
        retain(env, entity_name);
        retain(env, predicate);
        retain(env, sort);
        {
            let mut host = env.objc.borrow_mut::<NSFetchRequestHostObject>(req);
            host.entity = entity;
            host.entity_name = entity_name;
            host.predicate = predicate;
            host.sort_descriptors = sort;
            host.fetch_limit = limit;
            host.fetch_offset = offset;
            host.fetch_batch_size = batch;
            host.returns_objects_as_faults = as_faults;
            host.includes_subentities = subentities;
        }
        return req;
    }
    let template = if let Some(name) = &runtime_name {
        env.objc
            .borrow::<NSManagedObjectModelHostObject>(this)
            .model
            .as_ref()
            .and_then(|model| model.templates.get(name).cloned())
    } else {
        None
    };
    if name != nil {
        let _name = ns_string::to_rust_string(env, name);
        log!("Core Data fetchRequestFromTemplateWithName: {:?} found={}", _name, template.is_some());
    }
    let Some(template) = template else {
        let req: id = msg_class![env; NSFetchRequest new];
        autorelease(env, req);
        return req;
    };
    let entity_name_obj = ns_string::from_rust_string(env, template.entity.clone());
    let req: id = msg_class![env; NSFetchRequest fetchRequestWithEntityName:entity_name_obj];
    release(env, entity_name_obj);
    let entity = entity_description_for_name(env, this, &template.entity);
    if entity != nil {
        () = msg![env; req setEntity:entity];
    }
    let properties = env
        .objc
        .borrow::<NSEntityDescriptionHostObject>(entity)
        .properties
        .clone();
    let mut filters = Vec::new();
    for (property, value) in template.constants {
        let attribute_type = properties
            .get(&property)
            .and_then(|property| match property.kind {
                PropertyKind::Attribute { attribute_type } => Some(attribute_type),
                _ => None,
            })
            .unwrap_or(0);
        let object = match value {
            Some(value) => plist_to_object(env, value, attribute_type),
            None => nil,
        };
        if object != nil {
            retain(env, object);
        }
        filters.push((property, object));
    }
    for (property, variable) in template.filters {
        let variable_name = ns_string::from_rust_string(env, variable);
        let value: id = if variables != nil {
            msg![env; variables objectForKey:variable_name]
        } else {
            nil
        };
        release(env, variable_name);
        if value != nil {
            retain(env, value);
        }
        filters.push((property, value));
    }
    if matches!(
        runtime_name.as_deref(),
        Some("FreeUnits" | "UnitsWithType" | "ShipsWithType" | "AllShips" | "ForeignShips")
    ) {
        let mut details = Vec::new();
        for (property, value) in &filters {
            if *value == nil {
                details.push(format!("{}=nil", property));
            } else if is_kind_of(env, *value, "NSString") {
                details.push(format!(
                    "{}={:?}",
                    property,
                    ns_string::to_rust_string(env, *value).into_owned()
                ));
            } else {
                let value_object = *value;
                let desc: id = msg![env; value_object description];
                details.push(format!(
                    "{}={:?}",
                    property,
                    if desc == nil { String::from("<nil>") } else { ns_string::to_rust_string(env, desc).into_owned() }
                ));
            }
        }
        log!("Core Data template {:?} filters=[{}]", runtime_name, details.join(", "));
    }
    let old_filters = {
        let host = env.objc.borrow_mut::<NSFetchRequestHostObject>(req);
        std::mem::replace(&mut host.template_filters, filters)
    };
    for (_, value) in old_filters {
        if value != nil {
            release(env, value);
        }
    }
    req
}

- (id)fetchRequestTemplateForName:(id)name {
    if name == nil {
        return nil;
    }
    let name = ns_string::to_rust_string(env, name).into_owned();
    env.objc
        .borrow::<NSManagedObjectModelHostObject>(this)
        .runtime_templates
        .get(&name)
        .copied()
        .unwrap_or(nil)
}

- (())setFetchRequestTemplate:(id)template forName:(id)name {
    if name == nil {
        return;
    }
    let name = ns_string::to_rust_string(env, name).into_owned();
    if template != nil {
        retain(env, template);
    }
    let old = env
        .objc
        .borrow_mut::<NSManagedObjectModelHostObject>(this)
        .runtime_templates
        .insert(name.clone(), template)
        .unwrap_or(nil);
    if old != nil {
        release(env, old);
    }
    if template != nil {
        let predicate: id = msg![env; template predicate];
        if predicate != nil {
            let fmt: id = msg![env; predicate predicateFormat];
            log!("Core Data runtime template {} predicate={:?} entityName={:?}", name, ns_string::to_rust_string(env, fmt).into_owned(), {
                let en: id = msg![env; template entityName];
                if en == nil { String::new() } else { ns_string::to_rust_string(env, en).into_owned() }
            });
        }
    }
}

@end

// =========================================================================
// NSManagedObjectContext
// =========================================================================

@implementation NSManagedObjectContext: NSObject

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::new(NSManagedObjectContextHostObject {
        persistent_store_coordinator: nil,
        parent_context: nil,
        undo_manager: nil,
        merge_policy: nil,
    });
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

- (id)init {
    this
}

- (id)initWithConcurrencyType:(NSInteger)_concurrency_type {
    this
}

- (())dealloc {
    let host = env.objc.borrow::<NSManagedObjectContextHostObject>(this);
    let (psc, undo) = (host.persistent_store_coordinator, host.undo_manager);
    release(env, psc);
    release(env, undo);
    // parent_context and merge_policy are weak / unretained
    env.objc.dealloc_object(this, &mut env.mem)
}

- (id)persistentStoreCoordinator {
    env.objc.borrow::<NSManagedObjectContextHostObject>(this).persistent_store_coordinator
}

- (())setPersistentStoreCoordinator:(id)coordinator {
    let old = env.objc.borrow::<NSManagedObjectContextHostObject>(this)
        .persistent_store_coordinator;
    release(env, old);
    retain(env, coordinator);
    env.objc.borrow_mut::<NSManagedObjectContextHostObject>(this)
        .persistent_store_coordinator = coordinator;
}

- (id)parentContext {
    env.objc.borrow::<NSManagedObjectContextHostObject>(this).parent_context
}

- (())setParentContext:(id)ctx {
    // Weak — no retain.
    env.objc.borrow_mut::<NSManagedObjectContextHostObject>(this).parent_context = ctx;
}

- (id)undoManager {
    env.objc.borrow::<NSManagedObjectContextHostObject>(this).undo_manager
}

- (())setUndoManager:(id)undo_manager {
    let old = env.objc.borrow::<NSManagedObjectContextHostObject>(this).undo_manager;
    release(env, old);
    retain(env, undo_manager);
    env.objc.borrow_mut::<NSManagedObjectContextHostObject>(this).undo_manager = undo_manager;
}

- (id)mergePolicy {
    env.objc.borrow::<NSManagedObjectContextHostObject>(this).merge_policy
}

- (())setMergePolicy:(id)policy {
    // Weak — no retain.
    env.objc.borrow_mut::<NSManagedObjectContextHostObject>(this).merge_policy = policy;
}

- (bool)hasChanges {
    true
}

- (bool)save:(MutPtr<id>)_error {
    match save_context(env, this) {
        Ok(()) => true,
        Err(error) => {
            log!("NSManagedObjectContext save: failed: {}", error);
            if !_error.is_null() {
                env.mem.write(_error, nil);
            }
            false
        }
    }
}

- (())reset {
    let coordinator = coordinator_for_context(env, this);
    if coordinator != nil {
        let count = env.objc.borrow::<NSPersistentStoreCoordinatorHostObject>(coordinator).records.len();
        log!("Core Data reset: dropping {} in-memory records", count);
        let records = {
            let host = env
                .objc
                .borrow_mut::<NSPersistentStoreCoordinatorHostObject>(coordinator);
            host.record_set.clear();
            host.records_by_entity.clear();
            std::mem::take(&mut host.records)
        };
        for record in records {
            if record != nil {
                release(env, record);
            }
        }
        env.objc
            .borrow_mut::<NSPersistentStoreCoordinatorHostObject>(coordinator)
            .loaded = false;
    }
}

- (())rollback {
    () = msg![env; this reset];
}

- (())undo {
    log!("NSManagedObjectContext undo: stubbed");
}

- (())redo {
    log!("NSManagedObjectContext redo: stubbed");
}

- (id)executeFetchRequest:(id)request // NSFetchRequest*
                    error:(MutPtr<id>)_error {
    if !_error.is_null() {
        // Leave *error alone on success; failure paths clear it only.
    }
    context_fetch_objects(env, this, request)
}

- (NSUInteger)countForFetchRequest:(id)request // NSFetchRequest*
                              error:(MutPtr<id>)_error {
    let results = context_fetch_objects(env, this, request);
    msg![env; results count]
}

- (id)existingObjectWithID:(id)_object_id // NSManagedObjectID*
                     error:(MutPtr<id>)_error {
    clear_error_out_parameter(env, _error);   // NSError**
    nil
}

- (id)objectWithID:(id)_object_id { // NSManagedObjectID*
    nil
}

- (id)objectRegisteredForID:(id)_object_id { // NSManagedObjectID*
    nil
}

- (())insertObject:(id)object { // NSManagedObject*
    if object == nil {
        return;
    }
    let coordinator = ensure_store_loaded(env, this);
    {
        let host = env.objc.borrow_mut::<NSManagedObjectHostObject>(object);
        if host.managed_object_context == nil {
            host.managed_object_context = this;
        }
    }
    if coordinator == nil {
        return;
    }
    let already_present = env
        .objc
        .borrow::<NSPersistentStoreCoordinatorHostObject>(coordinator)
        .record_set
        .contains(&object);
    if !already_present {
        retain(env, object);
        let entity_name = managed_object_entity_name(env, object).unwrap_or_default();
        let host = env
            .objc
            .borrow_mut::<NSPersistentStoreCoordinatorHostObject>(coordinator);
        host.records.push(object);
        host.record_set.insert(object);
        host.records_by_entity
            .entry(entity_name)
            .or_default()
            .push(object);
    }
}

- (())deleteObject:(id)object { // NSManagedObject*
    if object == nil {
        return;
    }
    let coordinator = coordinator_for_context(env, this);
    if coordinator == nil {
        return;
    }
    let entity_name = managed_object_entity_name(env, object);
    let removed = {
        let host = env.objc.borrow_mut::<NSPersistentStoreCoordinatorHostObject>(coordinator);
        if let Some(index) = host.records.iter().position(|&item| item == object) {
            let removed = host.records.remove(index);
            host.record_set.remove(&removed);
            if let Some(name) = &entity_name {
                if let Some(objects) = host.records_by_entity.get_mut(name) {
                    if let Some(index) = objects.iter().position(|&item| item == removed) {
                        objects.remove(index);
                    }
                }
            }
            Some(removed)
        } else {
            None
        }
    };
    if removed.is_some() {
        let count = env.objc.borrow::<NSPersistentStoreCoordinatorHostObject>(coordinator).records.len();
        if count >= 5690 || count % 1000 == 0 {
            let entity = managed_object_entity_snapshot(env, object).map(|e| e.name).unwrap_or_default();
            log!("Core Data deleteObject: entity={} now {} records", entity, count);
        }
    }
    if let Some(removed) = removed {
        env.objc
            .borrow_mut::<NSManagedObjectHostObject>(removed)
            .managed_object_context = nil;
        release(env, removed);
    }
}

- (())refreshObject:(id)_object mergeChanges:(bool)_merge {
    log!("NSManagedObjectContext refreshObject:mergeChanges: stubbed");
}

- (())processPendingChanges {
    log_dbg!("NSManagedObjectContext processPendingChanges: stubbed");
}

- (())mergeChangesFromContextDidSaveNotification:(id)_notification {
    log!("NSManagedObjectContext mergeChangesFromContextDidSaveNotification: stubbed");
}

- (())setMergeChangesFromContextDidSaveNotificationOnMain:(bool)_value {
    // Stub.
}

- (())performBlock:(id)block {
    if block != nil {
        () = msg![env; block invoke];
    }
}

- (())performBlockAndWait:(id)block {
    if block != nil {
        () = msg![env; block invoke];
    }
}

- (id)registeredObjects {
    msg_class![env; NSSet new]
}

- (id)insertedObjects {
    msg_class![env; NSSet new]
}

- (id)updatedObjects {
    msg_class![env; NSSet new]
}

- (id)deletedObjects {
    msg_class![env; NSSet new]
}

@end

// =========================================================================
// NSManagedObject
// =========================================================================

@implementation NSManagedObject: NSObject

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::new(NSManagedObjectHostObject {
        entity: nil,
        managed_object_context: nil,
        values: HashMap::new(),
    });
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

- (id)initWithEntity:(id)entity                        // NSEntityDescription*
insertIntoManagedObjectContext:(id)context {           // NSManagedObjectContext*
    retain(env, entity);
    env.objc.borrow_mut::<NSManagedObjectHostObject>(this).entity = entity;
    // context is weak.
    env.objc.borrow_mut::<NSManagedObjectHostObject>(this).managed_object_context = context;
    if context != nil {
        () = msg![env; context insertObject:this];
    }
    this
}

- (())dealloc {
    let (entity, values) = {
        let host = env.objc.borrow::<NSManagedObjectHostObject>(this);
        (
            host.entity,
            host.values.values().copied().collect::<Vec<id>>(),
        )
    };
    for value in values {
        if value != nil {
            release(env, value);
        }
    }
    release(env, entity);
    env.objc.dealloc_object(this, &mut env.mem)
}

- (id)entity {
    env.objc.borrow::<NSManagedObjectHostObject>(this).entity
}

- (id)managedObjectContext {
    env.objc.borrow::<NSManagedObjectHostObject>(this).managed_object_context
}

- (id)objectID {
    nil
}

- (bool)isInserted   { true  }
- (bool)isUpdated    { false }
- (bool)isDeleted    { false }
- (bool)isFault      { false }
- (bool)hasChanges   { false }

- (())willAccessValueForKey:(id)_key  {}
- (())didAccessValueForKey:(id)_key   {}
- (())willChangeValueForKey:(id)_key  {}
- (())didChangeValueForKey:(id)_key   {}

- (id)primitiveValueForKey:(id)key {
    if key == nil {
        return nil;
    }
    let key = ns_string::to_rust_string(env, key).into_owned();
    managed_object_value(env, this, &key)
}

- (())setPrimitiveValue:(id)value forKey:(id)key {
    if key == nil {
        return;
    }
    let key = ns_string::to_rust_string(env, key).into_owned();
    managed_object_set_key_value(env, this, &key, value);
}

- (id)changedValues         { msg_class![env; NSDictionary new] }
- (id)changedValuesForCurrentEvent { msg_class![env; NSDictionary new] }
- (id)committedValuesForKeys:(id)_keys { msg_class![env; NSDictionary new] }

- (())validateForInsert:(id)_error {}
- (())validateForUpdate:(id)_error {}
- (())validateForDelete:(id)_error {}
- (())awakeFromInsert {}
- (())awakeFromFetch  {}
- (())prepareForDeletion {}
- (())willSave  {}
- (())didSave   {}
- (())willTurnIntoFault {}
- (())didTurnIntoFault  {}

@end

// =========================================================================
// NSEntityDescription
// =========================================================================

@implementation NSEntityDescription: NSObject

+ (id)allocWithZone:(NSZonePtr)_zone {
    let props = msg_class![env; NSMutableDictionary new];
    let host_object = Box::new(NSEntityDescriptionHostObject {
        name: nil,
        managed_object_class_name: nil,
        properties_by_name: props,
        native_name: String::new(),
        native_class_name: "NSManagedObject".into(),
        properties: HashMap::new(),
        accessors_installed: false,
    });
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

+ (id)entityForName:(id)name                       // NSString*
    inManagedObjectContext:(id)context {            // NSManagedObjectContext*
    if name == nil || context == nil {
        return nil;
    }
    let entity_name = ns_string::to_rust_string(env, name).into_owned();
    let model = model_for_context(env, context);
    entity_description_for_name(env, model, &entity_name)
}

+ (id)insertNewObjectForEntityForName:(id)name     // NSString*
             inManagedObjectContext:(id)context {  // NSManagedObjectContext*
    if name == nil || context == nil {
        return nil;
    }
    let entity_name = ns_string::to_rust_string(env, name).into_owned();
    let model = model_for_context(env, context);
    let entity = entity_description_for_name(env, model, &entity_name);
    if entity == nil {
        log!("Core Data: entity {} is not in the model", entity_name);
        return nil;
    }
    let object = new_managed_object(env, entity, context);
    log!("Core Data insert entity={} class={} object={:?}", entity_name, env.objc.borrow::<NSEntityDescriptionHostObject>(entity).native_class_name, object);
    if object == nil {
        return nil;
    }
    () = msg![env; object awakeFromInsert];
    autorelease(env, object);
    object
}

- (())dealloc {
    let (name, class_name, props) = {
        let host = env.objc.borrow::<NSEntityDescriptionHostObject>(this);
        (
            host.name,
            host.managed_object_class_name,
            host.properties_by_name,
        )
    };
    release(env, name);
    release(env, class_name);
    release(env, props);
    env.objc.dealloc_object(this, &mut env.mem)
}

- (id)name {
    env.objc.borrow::<NSEntityDescriptionHostObject>(this).name
}

- (())setName:(id)name {
    let old = env.objc.borrow::<NSEntityDescriptionHostObject>(this).name;
    release(env, old);
    retain(env, name);
    let native = if name != nil {
        ns_string::to_rust_string(env, name).into_owned()
    } else {
        String::new()
    };
    let host = env.objc.borrow_mut::<NSEntityDescriptionHostObject>(this);
    host.name = name;
    host.native_name = native;
}

- (id)managedObjectClassName {
    env.objc.borrow::<NSEntityDescriptionHostObject>(this).managed_object_class_name
}

- (())setManagedObjectClassName:(id)name {
    let old = env.objc.borrow::<NSEntityDescriptionHostObject>(this).managed_object_class_name;
    release(env, old);
    retain(env, name);
    let native = if name != nil {
        ns_string::to_rust_string(env, name).into_owned()
    } else {
        "NSManagedObject".into()
    };
    let host = env.objc.borrow_mut::<NSEntityDescriptionHostObject>(this);
    host.managed_object_class_name = name;
    host.native_class_name = native;
    host.accessors_installed = false;
}

- (id)propertiesByName {
    env.objc.borrow::<NSEntityDescriptionHostObject>(this).properties_by_name
}

- (id)properties {
    let props = env.objc.borrow::<NSEntityDescriptionHostObject>(this).properties_by_name;
    msg![env; props allValues]
}

- (())setProperties:(id)_properties {
    log!("NSEntityDescription setProperties: stubbed");
}

- (id)subentities   { msg_class![env; NSArray new] }
- (id)subentitiesByName { msg_class![env; NSDictionary new] }
- (id)superentity   { nil }
- (bool)isAbstract  { false }
- (id)userInfo      { nil }

@end

// =========================================================================
// NSFetchRequest
// =========================================================================

@implementation NSFetchRequest: NSObject

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::new(NSFetchRequestHostObject {
        entity: nil,
        entity_name: nil,
        template_filters: Vec::new(),
        predicate: nil,
        sort_descriptors: nil,
        fetch_limit: 0,
        fetch_offset: 0,
        fetch_batch_size: 0,
        returns_objects_as_faults: true,
        includes_subentities: true,
    });
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

+ (id)fetchRequestWithEntityName:(id)name { // NSString*
    log!("NSFetchRequest fetchRequestWithEntityName: {:?}", if name == nil { String::new() } else { ns_string::to_rust_string(env, name).into_owned() });
    let req: id = msg_class![env; NSFetchRequest alloc];
    let req: id = msg![env; req initWithEntityName:name];
    autorelease(env, req)
}

- (id)initWithEntityName:(id)name { // NSString*
    retain(env, name);
    env.objc.borrow_mut::<NSFetchRequestHostObject>(this).entity_name = name;
    this
}

- (())dealloc {
    let (entity, entity_name, filters, predicate, sort) = {
        let host = env.objc.borrow::<NSFetchRequestHostObject>(this);
        (
            host.entity,
            host.entity_name,
            host.template_filters.clone(),
            host.predicate,
            host.sort_descriptors,
        )
    };
    for (_, value) in filters {
        if value != nil {
            release(env, value);
        }
    }
    release(env, entity);
    release(env, entity_name);
    release(env, predicate);
    release(env, sort);
    env.objc.dealloc_object(this, &mut env.mem)
}

- (id)entity {
    env.objc.borrow::<NSFetchRequestHostObject>(this).entity
}

- (())setEntity:(id)entity {
    let old = env.objc.borrow::<NSFetchRequestHostObject>(this).entity;
    release(env, old);
    retain(env, entity);
    env.objc.borrow_mut::<NSFetchRequestHostObject>(this).entity = entity;
}

- (id)entityName {
    let entity_name = env.objc.borrow::<NSFetchRequestHostObject>(this).entity_name;
    if entity_name != nil {
        return entity_name;
    }
    let entity = env.objc.borrow::<NSFetchRequestHostObject>(this).entity;
    if entity != nil {
        return env
            .objc
            .borrow::<NSEntityDescriptionHostObject>(entity)
            .name;
    }
    nil
}

- (id)predicate {
    env.objc.borrow::<NSFetchRequestHostObject>(this).predicate
}

- (())setPredicate:(id)predicate {
    let old = env.objc.borrow::<NSFetchRequestHostObject>(this).predicate;
    release(env, old);
    retain(env, predicate);
    env.objc.borrow_mut::<NSFetchRequestHostObject>(this).predicate = predicate;
}

- (id)sortDescriptors {
    env.objc.borrow::<NSFetchRequestHostObject>(this).sort_descriptors
}

- (())setSortDescriptors:(id)descs {
    let old = env.objc.borrow::<NSFetchRequestHostObject>(this).sort_descriptors;
    release(env, old);
    retain(env, descs);
    env.objc.borrow_mut::<NSFetchRequestHostObject>(this).sort_descriptors = descs;
}

- (NSUInteger)fetchLimit {
    env.objc.borrow::<NSFetchRequestHostObject>(this).fetch_limit as NSUInteger
}

- (())setFetchLimit:(NSUInteger)limit {
    env.objc.borrow_mut::<NSFetchRequestHostObject>(this).fetch_limit = limit as u64;
}

- (NSUInteger)fetchOffset {
    env.objc.borrow::<NSFetchRequestHostObject>(this).fetch_offset as NSUInteger
}

- (())setFetchOffset:(NSUInteger)offset {
    env.objc.borrow_mut::<NSFetchRequestHostObject>(this).fetch_offset = offset as u64;
}

- (NSUInteger)fetchBatchSize {
    env.objc.borrow::<NSFetchRequestHostObject>(this).fetch_batch_size as NSUInteger
}

- (())setFetchBatchSize:(NSUInteger)size {
    env.objc.borrow_mut::<NSFetchRequestHostObject>(this).fetch_batch_size = size as u64;
}

- (bool)returnsObjectsAsFaults {
    env.objc.borrow::<NSFetchRequestHostObject>(this).returns_objects_as_faults
}

- (())setReturnsObjectsAsFaults:(bool)value {
    env.objc.borrow_mut::<NSFetchRequestHostObject>(this).returns_objects_as_faults = value;
}

- (bool)includesSubentities {
    env.objc.borrow::<NSFetchRequestHostObject>(this).includes_subentities
}

- (())setIncludesSubentities:(bool)value {
    env.objc.borrow_mut::<NSFetchRequestHostObject>(this).includes_subentities = value;
}

- (bool)includesPendingChanges    { true  }
- (())setIncludesPendingChanges:(bool)_v {}

- (bool)returnsDistinctResults    { false }
- (())setReturnsDistinctResults:(bool)_v {}

- (id)propertiesToFetch           { nil }
- (())setPropertiesToFetch:(id)_v {}

- (id)propertiesToGroupBy         { nil }
- (())setPropertiesToGroupBy:(id)_v {}

- (id)havingPredicate             { nil }
- (())setHavingPredicate:(id)_v   {}

- (NSInteger)resultType           { 0 } // NSManagedObjectResultType
- (())setResultType:(NSInteger)_v {}

@end

// =========================================================================
// NSPropertyDescription (abstract base for NSAttributeDescription,
// NSRelationshipDescription, NSFetchedPropertyDescription)
// =========================================================================

@implementation NSPropertyDescription: NSObject

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::new(NSPropertyDescriptionHostObject {
        name: nil,
        optional: true,
        transient: false,
        user_info: nil,
        attribute_type: 0,
        default_value: nil,
        allows_external_binary_data_storage: false,
    });
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

- (())dealloc {
    let (name, user_info, default_value) = {
        let host = env.objc.borrow::<NSPropertyDescriptionHostObject>(this);
        (host.name, host.user_info, host.default_value)
    };
    release(env, name);
    release(env, user_info);
    release(env, default_value);
    env.objc.dealloc_object(this, &mut env.mem)
}

- (id)name {
    env.objc.borrow::<NSPropertyDescriptionHostObject>(this).name
}

- (())setName:(id)name {
    let old = env.objc.borrow::<NSPropertyDescriptionHostObject>(this).name;
    release(env, old);
    retain(env, name);
    env.objc.borrow_mut::<NSPropertyDescriptionHostObject>(this).name = name;
}

- (bool)isOptional {
    env.objc.borrow::<NSPropertyDescriptionHostObject>(this).optional
}

- (())setOptional:(bool)optional {
    env.objc.borrow_mut::<NSPropertyDescriptionHostObject>(this).optional = optional;
}

- (bool)isTransient {
    env.objc.borrow::<NSPropertyDescriptionHostObject>(this).transient
}

- (())setTransient:(bool)transient {
    env.objc.borrow_mut::<NSPropertyDescriptionHostObject>(this).transient = transient;
}

- (id)userInfo {
    env.objc.borrow::<NSPropertyDescriptionHostObject>(this).user_info
}

- (())setUserInfo:(id)info {
    let old = env.objc.borrow::<NSPropertyDescriptionHostObject>(this).user_info;
    release(env, old);
    retain(env, info);
    env.objc.borrow_mut::<NSPropertyDescriptionHostObject>(this).user_info = info;
}

- (id)entity { nil }
- (id)validationPredicates { msg_class![env; NSArray new] }
- (id)validationWarnings { msg_class![env; NSArray new] }
- (bool)isIndexed { false }
- (())setIndexed:(bool)_v {}
- (bool)isIndexedBySpotlight { false }
- (())setIndexedBySpotlight:(bool)_v {}
- (bool)isStoredInExternalRecord { false }
- (())setStoredInExternalRecord:(bool)_v {}

@end

// =========================================================================
// NSAttributeDescription
// Per Apple: <https://developer.apple.com/documentation/coredata/nsattributedescription>
// Describes a Core Data entity attribute (its type, default value, etc.).
// =========================================================================

@implementation NSAttributeDescription: NSPropertyDescription

- (NSInteger)attributeType {
    env.objc.borrow::<NSPropertyDescriptionHostObject>(this).attribute_type
}

- (())setAttributeType:(NSInteger)attr_type {
    env.objc.borrow_mut::<NSPropertyDescriptionHostObject>(this).attribute_type = attr_type;
}

- (id)defaultValue {
    env.objc.borrow::<NSPropertyDescriptionHostObject>(this).default_value
}

- (())setDefaultValue:(id)value {
    let old = env.objc.borrow::<NSPropertyDescriptionHostObject>(this).default_value;
    release(env, old);
    retain(env, value);
    env.objc.borrow_mut::<NSPropertyDescriptionHostObject>(this).default_value = value;
}

- (id)attributeValueClassName { nil }
- (())setAttributeValueClassName:(id)_name {}

- (id)valueTransformerName { nil }
- (())setValueTransformerName:(id)_name {}

- (bool)allowsExternalBinaryDataStorage {
    env.objc.borrow::<NSPropertyDescriptionHostObject>(this).allows_external_binary_data_storage
}

- (())setAllowsExternalBinaryDataStorage:(bool)value {
    env.objc.borrow_mut::<NSPropertyDescriptionHostObject>(this).allows_external_binary_data_storage = value;
}

@end

// =========================================================================
// NSRelationshipDescription
// =========================================================================

@implementation NSRelationshipDescription: NSPropertyDescription

- (id)destinationEntity { nil }
- (())setDestinationEntity:(id)_entity {}
- (id)inverseRelationship { nil }
- (())setInverseRelationship:(id)_rel {}
- (NSInteger)deleteRule { 0 } // NSNoActionDeleteRule
- (())setDeleteRule:(NSInteger)_rule {}
- (bool)isToMany { false }
- (NSUInteger)maxCount { 0 }
- (())setMaxCount:(NSUInteger)_count {}
- (NSUInteger)minCount { 0 }
- (())setMinCount:(NSUInteger)_count {}
- (bool)isOrdered { false }
- (())setOrdered:(bool)_v {}

@end

// =========================================================================
// NSFetchedResultsController
// =========================================================================

// A fetch without a section key has one section, even with no rows.
@implementation _PomeHLEFetchSection: NSObject
+ (id)allocWithZone:(NSZonePtr)_zone {
    env.objc.alloc_object(this, Box::<FetchSection>::default(), &mut env.mem)
}
- (id)objects {
    env.objc.borrow::<FetchSection>(this).objects
}
- (NSUInteger)numberOfObjects {
    let objects = env.objc.borrow::<FetchSection>(this).objects;
    if objects == nil {
        return 0;
    }
    msg![env; objects count]
}
- (id)name {
    let name = env.objc.borrow::<FetchSection>(this).name;
    if name != nil {
        return name;
    }
    ns_string::get_static_str(env, "")
}
- (id)indexTitle { nil }
- (())dealloc {
    let (objects, name) = {
        let host = env.objc.borrow::<FetchSection>(this);
        (host.objects, host.name)
    };
    release(env, objects);
    release(env, name);
    env.objc.dealloc_object(this, &mut env.mem)
}
@end

@implementation NSFetchedResultsController: NSObject

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::new(NSFetchedResultsControllerHostObject::default());
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

- (id)initWithFetchRequest:(id)fetch_request // NSFetchRequest*
      managedObjectContext:(id)context        // NSManagedObjectContext*
        sectionNameKeyPath:(id)section_key    // NSString*
                 cacheName:(id)cache_name {   // NSString*
    retain(env, context);
    retain(env, fetch_request);
    retain(env, section_key);
    retain(env, cache_name);
    let mut host = env.objc.borrow_mut::<NSFetchedResultsControllerHostObject>(this);
    host.fetch_request = fetch_request;
    host.context = context;
    host.section_name_key_path = section_key;
    host.cache_name = cache_name;
    this
}

- (())dealloc {
    let host = env.objc.borrow::<NSFetchedResultsControllerHostObject>(this);
    let (fetch_request, section_key, cache_name) = (
        host.fetch_request,
        host.section_name_key_path,
        host.cache_name,
    );
    let (results, sections, context) = (host.results, host.sections, host.context);
    release(env, results);
    release(env, sections);
    release(env, context);
    release(env, fetch_request);
    release(env, section_key);
    release(env, cache_name);
    env.objc.dealloc_object(this, &mut env.mem)
}

- (id)fetchRequest {
    env.objc.borrow::<NSFetchedResultsControllerHostObject>(this).fetch_request
}

- (id)managedObjectContext {
    env.objc.borrow::<NSFetchedResultsControllerHostObject>(this).context
}

- (id)sectionNameKeyPath {
    env.objc.borrow::<NSFetchedResultsControllerHostObject>(this).section_name_key_path
}

- (id)cacheName {
    env.objc.borrow::<NSFetchedResultsControllerHostObject>(this).cache_name
}

- (id)delegate {
    env.objc.borrow::<NSFetchedResultsControllerHostObject>(this).delegate
}

- (())setDelegate:(id)delegate {
    env.objc.borrow_mut::<NSFetchedResultsControllerHostObject>(this).delegate = delegate;
}

- (bool)performFetch:(MutPtr<id>)error {
    let host = env.objc.borrow::<NSFetchedResultsControllerHostObject>(this);
    let (context, request, key) = (host.context, host.fetch_request, host.section_name_key_path);
    let results: id = msg![env; context executeFetchRequest:request error:error];
    if results == nil { return false; }
    let sections: id = if key == nil {
        let section: id = msg_class![env; _PomeHLEFetchSection alloc];
        retain(env, results);
        env.objc.borrow_mut::<FetchSection>(section).objects = results;
        let array: id = msg_class![env; NSArray arrayWithObject:section];
        release(env, section);
        array
    } else {
        // Group rows by `valueForKeyPath:sectionNameKeyPath`, ordered by the
        // section value just like Core Data's fetched results controller.
        let count: NSUInteger = msg![env; results count];
        let mut groups: BTreeMap<String, (id, Vec<id>)> = BTreeMap::new();
        for i in 0..count {
            let object: id = msg![env; results objectAtIndex:i];
            if object == nil {
                continue;
            }
            let name_object: id = msg![env; object valueForKeyPath:key];
            let name_key = if name_object == nil {
                String::new()
            } else if is_kind_of(env, name_object, "NSString") {
                ns_string::to_rust_string(env, name_object).into_owned()
            } else {
                let desc: id = msg![env; name_object description];
                if desc != nil && is_kind_of(env, desc, "NSString") {
                    ns_string::to_rust_string(env, desc).into_owned()
                } else {
                    format!("{:?}", name_object)
                }
            };
            if let Some((_, objects)) = groups.get_mut(&name_key) {
                objects.push(object);
            } else {
                if name_object != nil {
                    retain(env, name_object);
                }
                groups.insert(name_key, (name_object, vec![object]));
            }
        }
        let array: id = msg_class![env; NSMutableArray array];
        for (_, (name_object, objects)) in groups {
            let section: id = msg_class![env; _PomeHLEFetchSection alloc];
            let capacity: NSUInteger = objects.len() as NSUInteger;
            let section_objects: id =
                msg_class![env; NSMutableArray arrayWithCapacity:capacity];
            for object in objects {
                () = msg![env; section_objects addObject:object];
            }
            retain(env, section_objects);
            {
                let host = env.objc.borrow_mut::<FetchSection>(section);
                host.objects = section_objects;
                host.name = name_object;
            }
            () = msg![env; array addObject:section];
            release(env, section);
        }
        array
    };
    retain(env, results);
    retain(env, sections);
    let host = env.objc.borrow_mut::<NSFetchedResultsControllerHostObject>(this);
    let old_results = std::mem::replace(&mut host.results, results);
    let old_sections = std::mem::replace(&mut host.sections, sections);
    release(env, old_sections);
    release(env, old_results);
    true
}

- (id)fetchedObjects {
    env.objc.borrow::<NSFetchedResultsControllerHostObject>(this).results
}

- (id)sections {
    env.objc.borrow::<NSFetchedResultsControllerHostObject>(this).sections
}

- (id)sectionIndexTitles {
    nil
}

- (id)indexPathForObject:(id)_object {
    nil
}

- (id)objectAtIndexPath:(id)index_path {
    if index_path == nil {
        return nil;
    }
    let sections = env
        .objc
        .borrow::<NSFetchedResultsControllerHostObject>(this)
        .sections;
    if sections == nil {
        return nil;
    }
    let section_index: NSInteger = msg![env; index_path section];
    let row: NSInteger = msg![env; index_path row];
    if section_index < 0 || row < 0 {
        return nil;
    }
    let section_count: NSUInteger = msg![env; sections count];
    if section_index as NSUInteger >= section_count {
        return nil;
    }
    let section_index_u: NSUInteger = section_index as NSUInteger;
    let section: id = msg![env; sections objectAtIndex:section_index_u];
    if section == nil {
        return nil;
    }
    let objects = env.objc.borrow::<FetchSection>(section).objects;
    if objects == nil {
        return nil;
    }
    let row_count: NSUInteger = msg![env; objects count];
    let result: id = if row as NSUInteger >= row_count {
        nil
    } else {
        let row_u: NSUInteger = row as NSUInteger;
        msg![env; objects objectAtIndex:row_u]
    };
    eprintln!(
        "PomeHLE::cd: FRC objectAtIndexPath self={:x} section={} row={} sections_count={} objects_count={} -> {:x} class={:?}",
        this.to_bits(),
        section_index,
        row,
        section_count,
        row_count,
        result.to_bits(),
        env.objc.try_get_class_name_of_object(result, &env.mem)
    );
    result
}

- (id)sectionForSectionIndexTitle:(id)_title atIndex:(NSInteger)_index {
    nil
}

@end


};
