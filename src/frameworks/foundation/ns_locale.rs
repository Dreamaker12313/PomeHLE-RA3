/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
//! `NSLocale`.

use super::ns_bundle::LANG_ID_TO_LANG_PROJ;
use super::{ns_array, ns_string};
use crate::dyld::{ConstantExports, HostConstant};
use crate::frameworks::core_foundation::cf_locale::{
    kCFLocaleCountryCode, kCFLocaleIdentifier, kCFLocaleLanguageCode,
};
use crate::objc::{
    autorelease, id, msg, nil, objc_classes, release, retain, ClassExports, HostObject, NSZonePtr,
};
use crate::window::{get_preferred_country_codes, get_preferred_language_codes};
use crate::Environment;

const NSLocaleCountryCode: &str = "NSLocaleCountryCode";
const NSLocaleLanguageCode: &str = "NSLocaleLanguageCode";
const NSLocaleVariantCode: &str = "NSLocaleVariantCode";
const NSLocaleIdentifier: &str = "NSLocaleIdentifier";
const NSLocaleCurrencyCode: &str = "currency";

pub const CONSTANTS: ConstantExports = &[
    (
        "_NSLocaleCountryCode",
        HostConstant::NSString(NSLocaleCountryCode),
    ),
    (
        "_NSLocaleLanguageCode",
        HostConstant::NSString(NSLocaleLanguageCode),
    ),
    (
        "_NSLocaleVariantCode",
        HostConstant::NSString(NSLocaleVariantCode),
    ),
    (
        "_NSLocaleIdentifier",
        HostConstant::NSString(NSLocaleIdentifier),
    ),
    (
        "_NSLocaleCurrencyCode",
        HostConstant::NSString(NSLocaleCurrencyCode),
    ),
    (
        "_NSLocaleCurrencySymbol",
        HostConstant::NSString("kCFLocaleCurrencySymbolKey"),
    ),
    (
        "_NSLocaleDecimalSeparator",
        HostConstant::NSString("kCFLocaleDecimalSeparatorKey"),
    ),
    (
        "_NSLocaleGroupingSeparator",
        HostConstant::NSString("kCFLocaleGroupingSeparatorKey"),
    ),
];

#[derive(Default)]
pub struct State {
    current_locale: Option<id>,
    system_locale: Option<id>,
    preferred_languages: Option<id>,
}
impl State {
    fn get(env: &mut Environment) -> &mut State {
        &mut env.framework_state.foundation.ns_locale
    }
}

/// Use `msg_class![env; NSLocale preferredLanguages]` rather than calling this
/// directly, because it may be slow and there is no caching.
fn get_preferred_languages(env: &mut Environment) -> Vec<String> {
    let options = env.options.as_ref();
    if let Some(ref preferred_languages) = options.preferred_languages {
        log!("The app requested your preferred languages. {:?} will reported based on your --preferred-languages= option.", preferred_languages);
        return preferred_languages.clone();
    }

    let languages = get_preferred_language_codes(env);
    let languages = filter_supported_languages(env, languages);
    if languages.is_empty() {
        let lang = "en".to_string();
        log!("The app requested your preferred languages. No information could be retrieved, so {:?} (English) will be reported.", lang);
        vec![lang]
    } else {
        log!("The app requested your preferred languages. {:?} will be reported based on your system language preferences.", languages);
        languages
    }
}

/// Names of the `.lproj` directories an app could use for a language code.
pub(crate) fn lproj_names_for_language(code: &str) -> Vec<String> {
    let base = code.split(['-', '_']).next().unwrap();
    let mut names: Vec<String> = Vec::new();
    if base == "zh" {
        // Chinese needs the script/region to tell Simplified and Traditional
        // apart.
        let traditional = ["Hant", "TW", "HK", "MO"].iter().any(|t| code.contains(t));
        if traditional {
            names.extend(["zh-Hant", "zh_TW", "zh-TW", "zh_HK"].map(String::from));
        } else {
            names.extend(["zh-Hans", "zh_CN", "zh-CN"].map(String::from));
        }
    } else if let Some(&(_, lprojs)) = LANG_ID_TO_LANG_PROJ.iter().find(|&&(c, _)| c == base) {
        names.extend(
            lprojs
                .iter()
                .map(|l| l.strip_suffix(".lproj").unwrap().to_string()),
        );
    }
    names.push(code.to_string());
    names.push(code.replace('-', "_"));
    names.push(base.to_string());
    names.into_iter().map(|n| format!("{n}.lproj")).collect()
}

/// The verified Red Alert iPhone build reads `zh-Hans` from `AppleLanguages`.
/// Its Chinese game text lives in `data.vfs` outside the `.lproj` directories.
/// A hybrid repack also places the 1.7.0 Chinese data next to the decrypted
/// 1.8.20 iPad executable (the latter reads `data_iphone.vfs` or `data_ipad.vfs`).
fn red_alert_has_simplified_chinese(env: &Environment) -> bool {
    let bundle_path = env.bundle.bundle_path();
    // A repack may add a Simplified Chinese localization table to an
    // otherwise English Red Alert build; the marker opts into zh-Hans.
    if env.fs.is_file(&bundle_path.join("PomeHLE_zh")) {
        return true;
    }
    let data_files: &[&str] = match (
        env.bundle.bundle_identifier(),
        env.bundle.bundle_version(),
    ) {
        ("com.ea.candcra.row", "1.7.0") => &["data.vfs"],
        ("com.ea.candcra.ipad.inc", "1.8.20") => &["data_iphone.vfs", "data_ipad.vfs"],
        _ => return false,
    };
    data_files.iter().any(|name| {
        let archive = bundle_path.join(name);
        env.fs.is_file(&archive) && env.fs.size(&archive) == Ok(103_553_477)
    })
}

/// Keep only the system languages the app is localized for, as most apps
/// just use the first preferred language and don't handle unsupported ones
/// well. If the app is localized but supports none of them, report English.
/// Apps without any localizations get the list unchanged.
fn filter_supported_languages(env: &Environment, languages: Vec<String>) -> Vec<String> {
    let bundle_path = env.bundle.bundle_path().to_owned();
    let is_localized = env
        .fs
        .enumerate(&bundle_path)
        .map(|mut entries| entries.any(|e| e.ends_with(".lproj")))
        .unwrap_or(false);
    if !is_localized {
        return languages;
    }

    let supported: Vec<String> = languages
        .iter()
        .filter(|code| {
            if lproj_names_for_language(code)
                .iter()
                .any(|name| env.fs.is_dir(&bundle_path.join(name)))
            {
                return true;
            }

            code.as_str() == "zh-Hans" && red_alert_has_simplified_chinese(env)
        })
        .cloned()
        .collect();
    if supported.is_empty() {
        log!(
            "None of your preferred languages {:?} are supported by the app, falling back to English.",
            languages
        );
        vec!["en".to_string()]
    } else {
        supported
    }
}

fn get_preferred_countries(env: &mut Environment) -> Vec<String> {
    let countries = get_preferred_country_codes(env);
    if countries.is_empty() {
        let country = "US".to_string();
        log!("The app requested your current locale. No country information could be retrieved, so {:?} will be reported.", country);
        vec![country]
    } else {
        log!("The app requested your current locale. {:?} will be reported based on your system region settings.", countries);
        countries
    }
}

/// Display names for the language codes an app is likely to ask about. The
/// names are written in their own language, like iOS does when the locale is
/// the locale being described.
fn language_display_name(code: &str) -> Option<&'static str> {
    let base = code
        .split(['-', '_'])
        .next()
        .unwrap_or(code)
        .to_ascii_lowercase();
    Some(match base.as_str() {
        "en" => "English",
        "zh" => "中文",
        "fr" => "Français",
        "de" => "Deutsch",
        "es" => "Español",
        "it" => "Italiano",
        "ja" => "日本語",
        "ko" => "한국어",
        "ru" => "Русский",
        "pt" => "Português",
        "ar" => "العربية",
        "nl" => "Nederlands",
        "sv" => "Svenska",
        "pl" => "Polski",
        "tr" => "Türkçe",
        "da" => "Dansk",
        "fi" => "Suomi",
        "no" | "nb" => "Norsk",
        "cs" => "Čeština",
        "el" => "Ελληνικά",
        "he" => "עברית",
        "hi" => "हिन्दी",
        "hu" => "Magyar",
        "id" => "Bahasa Indonesia",
        "ms" => "Bahasa Melayu",
        "ro" => "Română",
        "sk" => "Slovenčina",
        "th" => "ไทย",
        "uk" => "Українська",
        "vi" => "Tiếng Việt",
        _ => return None,
    })
}

fn country_display_name(code: &str) -> Option<&'static str> {
    Some(match code.to_ascii_uppercase().as_str() {
        "US" => "United States",
        "GB" => "United Kingdom",
        "FR" => "France",
        "DE" => "Germany",
        "IT" => "Italy",
        "ES" => "Spain",
        "PT" => "Portugal",
        "BR" => "Brazil",
        "RU" => "Russia",
        "JP" => "Japan",
        "KR" => "South Korea",
        "CN" => "China",
        "TW" => "Taiwan",
        "HK" => "Hong Kong",
        "AU" => "Australia",
        "CA" => "Canada",
        "NL" => "Netherlands",
        "SE" => "Sweden",
        "PL" => "Poland",
        "TR" => "Turkey",
        "SA" => "Saudi Arabia",
        "IN" => "India",
        "MX" => "Mexico",
        "CH" => "Switzerland",
        _ => return None,
    })
}

fn currency_display_name(code: &str) -> Option<&'static str> {
    Some(match code.to_ascii_uppercase().as_str() {
        "USD" => "US Dollar",
        "EUR" => "Euro",
        "GBP" => "British Pound",
        "JPY" => "Japanese Yen",
        "CNY" => "Chinese Yuan",
        "KRW" => "South Korean Won",
        "RUB" => "Russian Ruble",
        "AUD" => "Australian Dollar",
        "CAD" => "Canadian Dollar",
        "CHF" => "Swiss Franc",
        "BRL" => "Brazilian Real",
        _ => return None,
    })
}

/// "en_US" becomes "English (United States)".
fn identifier_display_name(identifier: &str) -> Option<String> {
    let mut parts = identifier.split(['-', '_']);
    let language = language_display_name(parts.next()?)?;
    let country = parts
        .find(|part| part.len() == 2)
        .and_then(country_display_name);
    Some(match country {
        Some(country) => format!("{language} ({country})"),
        None => language.to_string(),
    })
}

struct NSLocaleHostObject {
    /// `NSString *`
    country_code: id,
    /// `NSString *`
    language_code: id,
}
impl HostObject for NSLocaleHostObject {}

pub const CLASSES: ClassExports = objc_classes! {

(env, this, _cmd);

@implementation NSLocale: NSObject

+ (id)allocWithZone:(NSZonePtr)_zone {
    let host_object = Box::new(NSLocaleHostObject {
        country_code: nil,
        language_code: nil,
    });
    env.objc.alloc_object(this, host_object, &mut env.mem)
}

// The documentation isn't clear about what the format of the strings should be,
// but Super Monkey Ball does `isEqualToString:` against "fr", "es", "de", "it"
// and "ja", and its locale detection works properly, so presumably they do not
// usually have region suffixes.
+ (id)preferredLanguages {
    if let Some(existing) = State::get(env).preferred_languages {
        existing
    } else {
        let langs = get_preferred_languages(env);
        // These strings live for the whole app run on iOS, and some apps
        // (e.g. Inotia 1) over-release them, so make them immortal.
        let lang_ns_strings = langs.into_iter().map(|lang| {
            let lang: &'static str = Box::leak(lang.into_boxed_str());
            ns_string::get_static_str(env, lang)
        }).collect();
        let new = ns_array::from_vec(env, lang_ns_strings);
        State::get(env).preferred_languages = Some(new);
        new
    }
}

+ (id)currentLocale {
    if let Some(locale) = State::get(env).current_locale {
        locale
    } else {
        let countries = get_preferred_countries(env);
        let country_code = ns_string::from_rust_string(env, countries[0].clone());
        let languages = get_preferred_languages(env);
        let language_code = ns_string::from_rust_string(env, languages[0].clone());
        let host_object = NSLocaleHostObject {
            country_code,
            language_code,
        };
        let new_locale = env.objc.alloc_object(
            this,
            Box::new(host_object),
            &mut env.mem
        );
        State::get(env).current_locale = Some(new_locale);
        new_locale
    }
}
+ (id)autoupdatingCurrentLocale {
    // TODO: autoupdating part
    msg![env; this currentLocale]
}

+ (id)systemLocale {
    if let Some(locale) = State::get(env).system_locale {
        locale
    } else {
        let host_object = NSLocaleHostObject {
            // Was confirmed on the iOS Simulator
            country_code: nil,
            language_code: nil,
        };
        let new_locale = env.objc.alloc_object(
            this,
            Box::new(host_object),
            &mut env.mem
        );
        State::get(env).system_locale = Some(new_locale);
        new_locale
    }
}

+ (id)availableLocaleIdentifiers {
    let ids = [
        "en_US", "en_GB", "fr_FR", "de_DE", "it_IT", "es_ES", "pt_BR", "ru_RU", "ja_JP", "ko_KR",
        "zh_CN", "zh_TW", "zh-Hans", "zh-Hant", "nl_NL", "sv_SE", "pl_PL", "tr_TR",
    ];
    let strings: Vec<id> = ids
        .iter()
        .map(|s| ns_string::from_rust_string(env, (*s).to_string()))
        .collect();
    let arr = ns_array::from_vec(env, strings);
    autorelease(env, arr)
}

+ (id)ISOLanguageCodes {
    let codes = [
        "en", "fr", "de", "it", "es", "pt", "ru", "ja", "ko", "zh", "ar", "nl", "sv", "pl", "tr",
        "da", "fi", "nb", "no", "cs", "el", "he", "hi", "hu", "id", "ms", "ro", "sk", "th", "uk",
        "vi",
    ];
    let strings: Vec<id> = codes
        .iter()
        .map(|s| ns_string::from_rust_string(env, (*s).to_string()))
        .collect();
    let arr = ns_array::from_vec(env, strings);
    autorelease(env, arr)
}

+ (id)ISOCountryCodes {
    let codes = [
        "US", "GB", "FR", "DE", "IT", "ES", "PT", "BR", "RU", "JP", "KR", "CN", "TW", "HK", "AU",
        "CA", "NL", "SE", "PL", "TR", "SA", "IN", "MX", "CH",
    ];
    let strings: Vec<id> = codes
        .iter()
        .map(|s| ns_string::from_rust_string(env, (*s).to_string()))
        .collect();
    let arr = ns_array::from_vec(env, strings);
    autorelease(env, arr)
}

+ (id)ISOCurrencyCodes {
    let codes = ["USD", "EUR", "GBP", "JPY", "CNY", "KRW", "RUB", "AUD", "CAD", "CHF", "BRL"];
    let strings: Vec<id> = codes
        .iter()
        .map(|s| ns_string::from_rust_string(env, (*s).to_string()))
        .collect();
    let arr = ns_array::from_vec(env, strings);
    autorelease(env, arr)
}

+ (id)commonISOCurrencyCodes {
    msg![env; this ISOCurrencyCodes]
}

+ (id)localeWithLocaleIdentifier:(id)string { // NSString *
    let locale: id = msg![env; this alloc];
    let locale: id = msg![env; locale initWithLocaleIdentifier:string];
    autorelease(env, locale)
}

// TODO: constructors, more accessors

- (id)initWithLocaleIdentifier:(id)string { // NSString *
    let str = ns_string::to_rust_string(env, string);
    log_dbg!("[(NSLocale *){:?} initWithLocaleIdentifier:'{}']", this, str);
    // Identifiers look like "en", "en_US", "zh-Hans" or "en_US@currency=USD".
    // Only the language and the region (a two-letter code) are kept.
    // TODO: scripts and keywords
    let str = str.split('@').next().unwrap_or("").to_string();
    let mut parts = str.split(['_', '-']);
    let language = parts.next().unwrap_or("").to_lowercase();
    let country = parts.find(|part| part.len() == 2 && part.chars().all(|c| c.is_ascii_uppercase()));
    let language = ns_string::from_rust_string(env, language);
    let country = country.map_or(nil, |country| ns_string::from_rust_string(env, country.to_string()));
    assert!(env.objc.borrow::<NSLocaleHostObject>(this).language_code == nil);
    let host_object = env.objc.borrow_mut::<NSLocaleHostObject>(this);
    host_object.language_code = language;
    host_object.country_code = country;
    this
}

- (())dealloc {
    let &NSLocaleHostObject { country_code, language_code } = env.objc.borrow::<NSLocaleHostObject>(this);
    release(env, country_code);
    release(env, language_code);
    env.objc.dealloc_object(this, &mut env.mem)
}

// NSCopying implementation
- (id)copyWithZone:(NSZonePtr)_zone {
    retain(env, this)
}

- (id)localeIdentifier {
    let locale_id_key = ns_string::get_static_str(env, NSLocaleIdentifier);
    msg![env; this objectForKey:locale_id_key]
}

- (id)objectForKey:(id)key {
    let key_str: &str = &ns_string::to_rust_string(env, key);
    match key_str {
        // Note: this is not the cleanest separation between NS and CF parts
        // But it does work on the iOS Simulator
        // TODO: Define NSLocaleCountryCode _as_ kCFLocaleCountryCode
        NSLocaleCountryCode | kCFLocaleCountryCode => {
            let &NSLocaleHostObject { country_code, .. } = env.objc.borrow(this);
            country_code
        },
        // TODO: Define NSLocaleIdentifier _as_ kCFLocaleIdentifier
        NSLocaleIdentifier | kCFLocaleIdentifier => {
            let &NSLocaleHostObject { country_code, language_code } = env.objc.borrow(this);
            assert!(language_code != nil); // TODO
            let locale_id_str = if country_code == nil {
                ns_string::to_rust_string(env, language_code).to_string()
            } else {
                format!(
                    "{}_{}",
                    ns_string::to_rust_string(env, language_code),
                    ns_string::to_rust_string(env, country_code)
                )
            };
            let res = ns_string::from_rust_string(env, locale_id_str);
            autorelease(env, res)
        },
        NSLocaleLanguageCode | kCFLocaleLanguageCode => {
            let &NSLocaleHostObject { language_code, .. } = env.objc.borrow(this);
            language_code
        },
        NSLocaleVariantCode => nil,
        "currency" | "kCFLocaleCurrencyCodeKey" => ns_string::get_static_str(env, "USD"),
        "kCFLocaleCurrencySymbolKey" => ns_string::get_static_str(env, "$"),
        "kCFLocaleDecimalSeparatorKey" => ns_string::get_static_str(env, "."),
        "kCFLocaleGroupingSeparatorKey" => ns_string::get_static_str(env, ","),
        other => {
            log_dbg!("TODO: [(NSLocale *){:?} objectForKey:{:?}] -> nil", this, other);
            nil
        }
    }
}

- (id)displayNameForKey:(id)key value:(id)value {
    if key == nil || value == nil {
        return nil;
    }
    // The documented values are all strings, but be forgiving about apps
    // passing something else.
    let ns_string_class = env.objc.get_known_class("NSString", &mut env.mem);
    if !msg![env; value isKindOfClass:ns_string_class] {
        log_dbg!("TODO: [(NSLocale *){:?} displayNameForKey:{:?} value:{:?}] -> nil", this, key, value);
        return nil;
    }
    let key_str = ns_string::to_rust_string(env, key);
    let value_str = ns_string::to_rust_string(env, value);
    let name = match &*key_str {
        NSLocaleLanguageCode | kCFLocaleLanguageCode => {
            language_display_name(&value_str).map(str::to_string)
        },
        NSLocaleCountryCode | kCFLocaleCountryCode => {
            country_display_name(&value_str).map(str::to_string)
        },
        NSLocaleIdentifier | kCFLocaleIdentifier => identifier_display_name(&value_str),
        NSLocaleCurrencyCode | "kCFLocaleCurrencyCodeKey" => {
            currency_display_name(&value_str).map(str::to_string)
        },
        other => {
            log_dbg!("TODO: [(NSLocale *){:?} displayNameForKey:{:?} value:{:?}] -> value", this, other, value_str);
            return value;
        }
    };
    match name {
        Some(name) => {
            let res = ns_string::from_rust_string(env, name);
            autorelease(env, res)
        },
        None => {
            log_dbg!("TODO: [(NSLocale *){:?} displayNameForKey:{:?} value:{:?}] -> value", this, key_str, value_str);
            value
        }
    }
}

@end

};
