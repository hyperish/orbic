//! From `hyve::trace` records, which arrive one by one, to whole
//! OpenTelemetry spans.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::SystemTime;

use hyve::Value;
use hyve::serde::to_json;
use hyve::trace::{Kind, Level, Record, TraceContext};
use opentelemetry::trace::{
    Event, SpanContext, SpanId, SpanKind, Status, TraceFlags, TraceId, TraceState,
};
use opentelemetry::{InstrumentationScope, KeyValue};
use opentelemetry_sdk::trace::{SpanData, SpanEvents, SpanLinks};

/// The HTTP adapter's record of a request's outcome
/// (`docs/03-adapters-and-pipeline.md` §1, 요청 추적).
const OUTCOME: &str = "http.server.request.duration";

/// Events kept for one span, as OpenTelemetry's `SpanLimits`.
const MAX_EVENTS: usize = 128;

/// The spans that are open, by ID.
#[derive(Default)]
pub(crate) struct Spans(Mutex<HashMap<u64, Open>>);

struct Open {
    start: SystemTime,
    /// The parent is not one of ours: another service called.
    called: bool,
    outcome: Option<Value>,
    events: SpanEvents,
}

impl Spans {
    /// Adds a record to its span, and gives the span out when it closes.
    pub(crate) fn take(&self, record: Record) -> Option<SpanData> {
        let Record {
            context,
            name,
            kind,
            fields,
            ..
        } = record;
        if !context.sampled {
            return None;
        }
        let now = SystemTime::now();
        let id = low(context.span_id);
        let mut spans = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match kind {
            Kind::Open => {
                let parent = context.parent.map(low);
                let called = parent.is_some_and(|p| !spans.contains_key(&p));
                let open = Open {
                    start: now,
                    called,
                    outcome: None,
                    events: SpanEvents::default(),
                };
                spans.insert(id, open);
                None
            }
            Kind::Close => {
                let open = spans.remove(&id)?;
                drop(spans);
                Some(open.close(&context, name, now))
            }
            Kind::Gauge(_) if name == OUTCOME => {
                spans.get_mut(&id)?.outcome = Some(fields);
                None
            }
            Kind::Log(_) | Kind::Count(_) | Kind::Gauge(_) => {
                let events = &mut spans.get_mut(&id)?.events;
                if events.events.len() == MAX_EVENTS {
                    events.dropped_count += 1;
                } else {
                    let attributes = event(&kind, fields);
                    events.events.push(Event::new(name, now, attributes, 0));
                }
                None
            }
        }
    }
}

impl Open {
    fn close(self, context: &TraceContext, name: String, now: SystemTime) -> SpanData {
        let mut attributes = vec![KeyValue::new(
            "orbic.request_id",
            context.request_id.as_str().to_owned(),
        )];
        let mut status = Status::Unset;
        let kind = if self.outcome.is_some() {
            SpanKind::Server
        } else {
            SpanKind::Internal
        };
        if let Some(outcome) = self.outcome {
            if let Some(Value::String(error)) = outcome.get("error.type") {
                status = Status::error(error.clone());
            }
            append(&mut attributes, outcome);
        }
        SpanData {
            span_context: SpanContext::new(
                TraceId::from_bytes(context.trace_id.to_bytes()),
                SpanId::from_bytes(low(context.span_id).to_be_bytes()),
                TraceFlags::SAMPLED,
                false,
                TraceState::NONE,
            ),
            parent_span_id: context.parent.map_or(SpanId::INVALID, |p| {
                SpanId::from_bytes(low(p).to_be_bytes())
            }),
            parent_span_is_remote: self.called,
            span_kind: kind,
            name: name.into(),
            start_time: self.start,
            end_time: now,
            attributes,
            dropped_attributes_count: 0,
            events: self.events,
            links: SpanLinks::default(),
            status,
            instrumentation_scope: InstrumentationScope::builder("orbic")
                .with_version(env!("CARGO_PKG_VERSION"))
                .build(),
        }
    }
}

/// W3C span IDs are the low half of `hyve::trace`'s.
fn low(id: hyve::Ulid) -> u64 {
    id.to_u128() as u64
}

fn event(kind: &Kind, fields: Value) -> Vec<KeyValue> {
    let mut attributes = Vec::new();
    match kind {
        Kind::Log(level) => attributes.push(KeyValue::new(
            "level",
            match level {
                Level::Debug => "DEBUG",
                Level::Info => "INFO",
                Level::Warn => "WARN",
                Level::Error => "ERROR",
            },
        )),
        Kind::Count(n) => attributes.push(KeyValue::new(
            "value",
            i64::try_from(*n).unwrap_or(i64::MAX),
        )),
        Kind::Gauge(v) => attributes.push(KeyValue::new("value", *v)),
        Kind::Open | Kind::Close => {}
    }
    append(&mut attributes, fields);
    attributes
}

/// A map's entries, or a single value as `fields`.
fn append(attributes: &mut Vec<KeyValue>, fields: Value) {
    let entries = match fields {
        Value::Map(entries) => entries,
        single => vec![("fields".to_owned(), single)],
    };
    for (key, value) in entries {
        attributes.push(match value {
            Value::Null => continue,
            Value::Bool(v) => KeyValue::new(key, v),
            Value::Int(v) => KeyValue::new(key, v),
            Value::Float(v) => KeyValue::new(key, v),
            Value::String(v) => KeyValue::new(key, v),
            // OpenTelemetry has no unsigned numbers or nested attributes.
            Value::UInt(v) => KeyValue::new(key, v.to_string()),
            nested @ (Value::List(_) | Value::Map(_)) => KeyValue::new(key, to_json(&nested)),
        });
    }
}
