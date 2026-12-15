/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
#![allow(dead_code)]
//! Minimal reader for UIKit's binary `NIBArchive` format, for the ARM64
//! prototype. This only decodes the object graph; turning objects into guest
//! objects is the session's job.

use nibarchive::{NIBArchive, ValueVariant};
use std::path::Path;

#[derive(Debug, Clone)]
pub struct OutletConnection {
    pub label: String,
    pub source: u32,
    pub destination: u32,
}

pub struct Nib64 {
    archive: NIBArchive,
}

impl Nib64 {
    pub fn from_path(path: &Path) -> Result<Self, String> {
        let archive = NIBArchive::from_file(path)
            .map_err(|e| format!("Could not parse nib {}: {e}", path.display()))?;
        Ok(Self { archive })
    }

    pub fn object_count(&self) -> usize {
        self.archive.objects().len()
    }

    pub fn class_name(&self, index: u32) -> Option<&str> {
        let object = self.archive.objects().get(index as usize)?;
        Some(object.class_name(self.archive.class_names()).name())
    }

    pub fn value(&self, index: u32, key: &str) -> Option<&ValueVariant> {
        let object = self.archive.objects().get(index as usize)?;
        object
            .values(self.archive.values())
            .iter()
            .find(|value| value.key(self.archive.keys()) == key)
            .map(|value| value.value())
    }

    pub fn string(&self, index: u32) -> Option<String> {
        let ValueVariant::Data(bytes) = self.value(index, "NS.bytes")? else {
            return None;
        };
        String::from_utf8(bytes.clone()).ok()
    }

    pub fn proxy_identifier(&self, index: u32) -> Option<String> {
        if self.class_name(index)? != "UIProxyObject" {
            return None;
        }
        let ValueVariant::ObjectRef(identifier) = self.value(index, "UIProxiedObjectIdentifier")?
        else {
            return None;
        };
        self.string(*identifier)
    }

    pub fn array_refs(&self, index: u32) -> Vec<u32> {
        let Some(object) = self.archive.objects().get(index as usize) else {
            return Vec::new();
        };
        let mut refs = Vec::new();
        for value in object.values(self.archive.values()) {
            if let ValueVariant::ObjectRef(target) = value.value() {
                if matches!(self.class_name(index), Some("NSArray" | "NSMutableArray")) {
                    refs.push(*target);
                }
            }
        }
        refs
    }

    /// `UIClassSwapper` resolves the class name the nib was authored with to
    /// the class the runtime should instantiate.
    pub fn class_swapper(&self, index: u32) -> Option<(String, String)> {
        if self.class_name(index)? != "UIClassSwapper" {
            return None;
        }
        let ValueVariant::ObjectRef(actual) = self.value(index, "UIClassName")? else {
            return None;
        };
        let ValueVariant::ObjectRef(original) = self.value(index, "UIOriginalClassName")? else {
            return None;
        };
        Some((self.string(*actual)?, self.string(*original)?))
    }

    /// Geometry values are `type byte + N floats (type 6) or doubles (type 7)`.
    pub fn geometry(&self, index: u32, key: &str) -> Option<[f64; 4]> {
        let ValueVariant::Data(bytes) = self.value(index, key)? else {
            return None;
        };
        let mut numbers = [0.0; 4];
        match *bytes.first()? {
            6 => {
                for (i, number) in numbers.iter_mut().enumerate() {
                    let start = 1 + i * 4;
                    *number =
                        f32::from_le_bytes(bytes.get(start..start + 4)?.try_into().ok()?) as f64;
                }
            }
            7 => {
                for (i, number) in numbers.iter_mut().enumerate() {
                    let start = 1 + i * 8;
                    *number = f64::from_le_bytes(bytes.get(start..start + 8)?.try_into().ok()?);
                }
            }
            _ => return None,
        }
        Some(numbers)
    }

    pub fn top_level_objects(&self) -> Vec<u32> {
        let Some(ValueVariant::ObjectRef(array)) = self.value(0, "UINibTopLevelObjectsKey") else {
            return Vec::new();
        };
        self.array_refs(*array)
    }

    pub fn outlet_connections(&self) -> Vec<OutletConnection> {
        let mut connections = Vec::new();
        for index in 0..self.object_count() as u32 {
            if self.class_name(index) != Some("UIRuntimeOutletConnection") {
                continue;
            }
            let Some(ValueVariant::ObjectRef(label)) = self.value(index, "UILabel") else {
                continue;
            };
            let Some(ValueVariant::ObjectRef(source)) = self.value(index, "UISource") else {
                continue;
            };
            let Some(ValueVariant::ObjectRef(destination)) = self.value(index, "UIDestination")
            else {
                continue;
            };
            let Some(label) = self.string(*label) else {
                continue;
            };
            connections.push(OutletConnection {
                label,
                source: *source,
                destination: *destination,
            });
        }
        connections
    }
}
