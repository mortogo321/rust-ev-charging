//! Checks the message types against the official schemas. Instances are generated from the schemas
//! themselves, so a field that is missing, misnamed or dropped cannot go unnoticed.

use std::fs;

use ocpp::{Action, Call, CallError, ErrorCode, Version, decode_result, schema, v16, v201};
use serde::Serialize;
use serde_json::{Map, Value, json, value::RawValue};

const TIMESTAMP: &str = "2027-01-01T10:00:00.000Z";
const UNFAMILIAR: &str = "AddedByALaterRelease";

/// One request or response: its schema and the round trip through our type.
struct Message {
    version: Version,
    action: &'static str,
    is_request: bool,
    schema: Value,
    round_trip: fn(&Value) -> Result<Value, CallError>,
}

impl Message {
    fn name(&self) -> String {
        let direction = if self.is_request {
            "request"
        } else {
            "response"
        };
        format!("{} {} {direction}", self.version, self.action)
    }

    fn check_schema(&self, payload: &Value) {
        let check = if self.is_request {
            schema::validate_request
        } else {
            schema::validate_response
        };
        if let Err(error) = check(self.version, self.action, payload) {
            panic!("{} {error}\n{payload}", self.version);
        }
    }

    /// The schema node behind a reference, if it is one.
    fn resolve<'a>(&'a self, node: &'a Value) -> &'a Value {
        match node["$ref"].as_str() {
            Some(reference) => {
                let pointer = reference.trim_start_matches('#');
                self.schema.pointer(pointer).expect("reference resolves")
            }
            None => node,
        }
    }

    fn instance(&self, node: &Value, only_required: bool) -> Value {
        let node = self.resolve(node);
        if let Some(values) = node["enum"].as_array() {
            return values[0].clone();
        }
        match node["type"].as_str() {
            Some("object") => {
                let mut object = Map::new();
                for (name, property) in properties(node) {
                    if !only_required || is_required(node, name) {
                        object.insert(name.clone(), self.instance(property, only_required));
                    }
                }
                Value::Object(object)
            }
            Some("array") => {
                let length = node["minItems"].as_u64().unwrap_or(1);
                (0..length)
                    .map(|_| self.instance(&node["items"], only_required))
                    .collect()
            }
            // The longest allowed string, to prove that no limit is tighter than the schema's.
            Some("string") if node["format"] == "date-time" => json!(TIMESTAMP),
            Some("string") => {
                let length = node["maxLength"].as_u64().unwrap_or(4);
                json!("x".repeat(usize::try_from(length).expect("length fits")))
            }
            Some("integer") => json!(1),
            Some("number") => json!(1.5),
            Some("boolean") => json!(true),
            None => json!({"any": ["shape"]}),
            Some(other) => panic!("unsupported schema type {other}"),
        }
    }

    /// Every property in the schema, as a pointer into the full instance.
    fn fields(&self) -> Vec<Field<'_>> {
        let mut fields = Vec::new();
        self.collect(&self.schema, "", &mut fields);
        fields
    }

    fn collect<'a>(&'a self, node: &'a Value, pointer: &str, fields: &mut Vec<Field<'a>>) {
        let node = self.resolve(node);
        if node["type"] == "array" {
            self.collect(&node["items"], &format!("{pointer}/0"), fields);
        }
        for (name, property) in properties(node) {
            let child = format!("{pointer}/{name}");
            fields.push(Field {
                pointer: child.clone(),
                parent: pointer.to_owned(),
                name: name.clone(),
                required: is_required(node, name),
                schema: self.resolve(property),
            });
            self.collect(property, &child, fields);
        }
    }

    fn full(&self) -> Value {
        self.instance(&self.schema, false)
    }

    fn assert_round_trips(&self, instance: &Value) {
        self.check_schema(instance);
        let encoded = (self.round_trip)(instance)
            .unwrap_or_else(|error| panic!("{}: {error}\n{instance}", self.name()));
        self.check_schema(&encoded);
        assert!(
            same(instance, &encoded),
            "{}\n sent {instance}\n  got {encoded}",
            self.name()
        );
    }

    /// Expects the payload to be refused for the right reason, and the answer to name the field.
    fn assert_refused(&self, payload: &Value, field: &Field<'_>, code: ErrorCode) {
        let error = (self.round_trip)(payload).expect_err(&field.pointer);
        assert_eq!(error.code, code, "{} {}", self.name(), field.pointer);
        assert!(
            error.description.contains(&field.name),
            "{}: {error}",
            self.name()
        );
    }
}

struct Field<'a> {
    pointer: String,
    parent: String,
    name: String,
    required: bool,
    schema: &'a Value,
}

fn properties(node: &Value) -> impl Iterator<Item = (&String, &Value)> {
    node["properties"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, _)| *name != "customData")
}

fn is_required(node: &Value, name: &str) -> bool {
    node["required"]
        .as_array()
        .is_some_and(|required| required.iter().any(|entry| entry == name))
}

/// JSON equality with numbers compared by value.
fn same(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, a)| b.get(key).is_some_and(|b| same(a, b)))
        }
        _ => left == right,
    }
}

/// Replaces a value that the full instance is known to contain.
fn with(mut instance: Value, pointer: &str, value: Value) -> Value {
    *instance.pointer_mut(pointer).expect("pointer exists") = value;
    instance
}

fn request<A: Action>(payload: &Value) -> Result<Value, CallError> {
    let call = Call {
        id: "1".to_owned(),
        action: A::NAME.to_owned(),
        payload: raw(payload),
    };
    call.decode::<A>().map(encoded)
}

fn response<A: Action>(payload: &Value) -> Result<Value, CallError> {
    decode_result::<A>(&raw(payload)).map(encoded)
}

fn raw(payload: &Value) -> Box<RawValue> {
    serde_json::value::to_raw_value(payload).expect("payload encodes")
}

fn encoded(payload: impl Serialize) -> Value {
    serde_json::to_value(payload).expect("payload encodes")
}

fn schema_of(version: Version, action: &str, is_request: bool) -> Value {
    let (folder, suffix) = match (version, is_request) {
        (Version::V16, true) => ("v16", ""),
        (Version::V16, false) => ("v16", "Response"),
        (Version::V201, true) => ("v201", "Request"),
        (Version::V201, false) => ("v201", "Response"),
    };
    let path = format!(
        "{}/schemas/{folder}/{action}{suffix}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{path}: {error}, run scripts/fetch-ocpp-schemas.sh"));
    serde_json::from_str(text.trim_start_matches('\u{feff}')).expect("schema is JSON")
}

fn both<A: Action>() -> [Message; 2] {
    let message = |is_request, round_trip| Message {
        version: A::VERSION,
        action: A::NAME,
        is_request,
        schema: schema_of(A::VERSION, A::NAME, is_request),
        round_trip,
    };
    [message(true, request::<A>), message(false, response::<A>)]
}

macro_rules! messages {
    ($module:ident: $($action:ident)+) => {
        [$(both::<$module::$action>()),+].into_iter().flatten()
    };
}

fn all_messages() -> Vec<Message> {
    let v16 = messages!(v16:
        Authorize BootNotification DataTransfer Heartbeat MeterValues SecurityEventNotification
        StartTransaction StatusNotification StopTransaction ChangeAvailability ChangeConfiguration
        GetConfiguration RemoteStartTransaction RemoteStopTransaction Reset SetChargingProfile
        TriggerMessage UnlockConnector);
    let v201 = messages!(v201:
        Authorize BootNotification DataTransfer Heartbeat MeterValues NotifyEvent
        SecurityEventNotification StatusNotification TransactionEvent ChangeAvailability
        GetVariables RequestStartTransaction RequestStopTransaction Reset SetChargingProfile
        SetVariables TriggerMessage UnlockConnector);
    v16.chain(v201).collect()
}

#[test]
fn instances_with_every_property_round_trip() {
    for message in all_messages() {
        message.assert_round_trips(&message.full());
    }
}

#[test]
fn instances_with_only_required_properties_round_trip() {
    for message in all_messages() {
        message.assert_round_trips(&message.instance(&message.schema, true));
    }
}

#[test]
fn every_enum_value_round_trips() {
    for message in all_messages() {
        for field in message.fields() {
            for value in field.schema["enum"].as_array().into_iter().flatten() {
                message.assert_round_trips(&with(message.full(), &field.pointer, value.clone()));
            }
        }
    }
}

#[test]
fn over_long_text_is_refused_by_field_name() {
    for message in all_messages() {
        for field in message.fields() {
            // Arrays of strings carry the limit on their items.
            let (pointer, limit) = match field.schema["maxLength"].as_u64() {
                Some(limit) => (field.pointer.clone(), limit),
                None => match field.schema["items"]["maxLength"].as_u64() {
                    Some(limit) => (format!("{}/0", field.pointer), limit),
                    None => continue,
                },
            };
            let too_long = "x".repeat(usize::try_from(limit).expect("length fits") + 1);
            let instance = with(message.full(), &pointer, json!(too_long));
            message.assert_refused(&instance, &field, ErrorCode::PropertyConstraintViolation);
        }
    }
}

#[test]
fn a_missing_required_field_is_refused_by_name() {
    for message in all_messages() {
        for field in message.fields().iter().filter(|field| field.required) {
            let mut instance = message.full();
            instance
                .pointer_mut(&field.parent)
                .and_then(Value::as_object_mut)
                .expect("parent is an object")
                .remove(&field.name);
            message.assert_refused(&instance, field, ErrorCode::OccurrenceConstraintViolation);
        }
    }
}

#[test]
fn a_wrong_type_is_refused_by_field_name() {
    for message in all_messages() {
        for field in message.fields() {
            // A property without a type accepts anything.
            let wrong = match field.schema["type"].as_str() {
                Some("integer" | "number" | "boolean") => json!("one"),
                Some(_) => json!(true),
                None => continue,
            };
            let instance = with(message.full(), &field.pointer, wrong);
            message.assert_refused(&instance, &field, ErrorCode::TypeConstraintViolation);
        }
    }
}

/// The fields typed as [`ocpp::Open`].
fn is_open(message: &Message, pointer: &str) -> bool {
    pointer.contains("/sampledValue/")
        || matches!(
            (message.version, message.action, pointer),
            (Version::V16, "StatusNotification", "/errorCode")
                | (Version::V16, "StopTransaction", "/reason")
                | (
                    Version::V201,
                    "TransactionEvent",
                    "/triggerReason"
                        | "/transactionInfo/chargingState"
                        | "/transactionInfo/stoppedReason"
                )
        )
}

#[test]
fn unfamiliar_values_are_kept_in_open_fields_and_refused_elsewhere() {
    for message in all_messages() {
        for field in message.fields() {
            if !field.schema["enum"].is_array() {
                continue;
            }
            let instance = with(message.full(), &field.pointer, json!(UNFAMILIAR));
            if is_open(&message, &field.pointer) {
                let encoded = (message.round_trip)(&instance).expect(&field.pointer);
                assert!(same(&instance, &encoded), "{} {encoded}", message.name());
            } else {
                message.assert_refused(&instance, &field, ErrorCode::PropertyConstraintViolation);
            }
        }
    }
}

#[test]
fn unknown_extra_fields_are_ignored() {
    for message in all_messages() {
        let mut instance = message.full();
        instance
            .as_object_mut()
            .expect("payloads are objects")
            .insert("customData".to_owned(), json!({"vendorId": "any"}));
        let encoded = (message.round_trip)(&instance).expect("extra field is ignored");
        assert!(encoded.get("customData").is_none(), "{}", message.name());
    }
}
