//! Reads the invocations out of an OTLP `ExportTraceServiceRequest`.
//!
//! Written by hand, so that only what is counted is ever looked at: URLs,
//! headers and stack traces are stepped over by their length and never copied.
//! Of an exception only its type and message are read, and both are cleaned
//! here before anything keeps them ([`errors`]). The descent has a fixed depth, so no nesting in the input can deepen
//! it, and every byte is visited at most twice.

use super::errors::{self, Failure};
use super::{Invocation, Trigger};

/// The most spans one batch may hold.
const MAX_SPANS: usize = 65_536;

/// Input that is no such request, or holds more than [`MAX_SPANS`].
#[derive(Debug, PartialEq)]
pub struct Malformed;

enum Field<'a> {
    Varint(u64),
    Fixed64(u64),
    Bytes(&'a [u8]),
    Fixed32,
}

impl<'a> Field<'a> {
    fn bytes(self) -> Result<&'a [u8], Malformed> {
        match self {
            Self::Bytes(bytes) => Ok(bytes),
            _ => Err(Malformed),
        }
    }

    fn fixed64(self) -> Result<u64, Malformed> {
        match self {
            Self::Fixed64(value) => Ok(value),
            _ => Err(Malformed),
        }
    }
}

fn varint(input: &mut &[u8]) -> Result<u64, Malformed> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = input.split_first().ok_or(Malformed)?;
        *input = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Ok(value);
        }
    }
    Err(Malformed)
}

fn take<'a>(input: &mut &'a [u8], length: u64) -> Result<&'a [u8], Malformed> {
    let length = usize::try_from(length).map_err(|_| Malformed)?;
    let (taken, rest) = input.split_at_checked(length).ok_or(Malformed)?;
    *input = rest;
    Ok(taken)
}

/// Calls `each` with every field of the message `input`.
fn fields<'a>(
    mut input: &'a [u8],
    mut each: impl FnMut(u64, Field<'a>) -> Result<(), Malformed>,
) -> Result<(), Malformed> {
    while !input.is_empty() {
        let key = varint(&mut input)?;
        let field = match key & 7 {
            0 => Field::Varint(varint(&mut input)?),
            1 => {
                let bytes = take(&mut input, 8)?;
                Field::Fixed64(u64::from_le_bytes(bytes.try_into().map_err(|_| Malformed)?))
            }
            2 => {
                let length = varint(&mut input)?;
                Field::Bytes(take(&mut input, length)?)
            }
            5 => {
                take(&mut input, 4)?;
                Field::Fixed32
            }
            _ => return Err(Malformed),
        };
        if key >> 3 == 0 {
            return Err(Malformed);
        }
        each(key >> 3, field)?;
    }
    Ok(())
}

/// An attribute's value, when it is one of the two kinds that are counted.
enum Value<'a> {
    String(&'a [u8]),
    Int(u64),
    Other,
}

/// The key and value of a `KeyValue`.
fn attribute(input: &[u8]) -> Result<(&[u8], Value<'_>), Malformed> {
    let mut key: &[u8] = &[];
    let mut value = Value::Other;
    fields(input, |number, field| {
        match number {
            1 => key = field.bytes()?,
            2 => fields(field.bytes()?, |number, field| {
                match (number, field) {
                    (1, Field::Bytes(string)) => value = Value::String(string),
                    (3, Field::Varint(int)) => value = Value::Int(int),
                    _ => value = Value::Other,
                }
                Ok(())
            })?,
            _ => {}
        }
        Ok(())
    })?;
    Ok((key, value))
}

/// The `service.name` of a `ResourceSpans`'s `Resource`.
fn service_name(resource_spans: &[u8]) -> Result<Option<&[u8]>, Malformed> {
    let mut name = None;
    fields(resource_spans, |number, field| {
        if number != 1 {
            return Ok(());
        }
        fields(field.bytes()?, |number, field| {
            if number == 1
                && let (b"service.name", Value::String(value)) = attribute(field.bytes()?)?
            {
                name = Some(value);
            }
            Ok(())
        })
    })?;
    Ok(name)
}

/// An exception's type, when it names one, and its message.
type Thrown<'a> = (Option<&'a [u8]>, &'a [u8]);

/// What an `Event` says was thrown, if it is an exception.
fn exception(event: &[u8]) -> Result<Option<Thrown<'_>>, Malformed> {
    let (mut name, mut kind, mut message) = (&[][..], None, &[][..]);
    fields(event, |number, field| {
        match number {
            2 => name = field.bytes()?,
            3 => match attribute(field.bytes()?)? {
                (b"exception.type", Value::String(value)) => kind = Some(value),
                (b"exception.message", Value::String(value)) => message = value,
                _ => {}
            },
            _ => {}
        }
        Ok(())
    })?;
    Ok((name == b"exception").then_some((kind, message)))
}

/// What a failed invocation with `outcome` failed with: `thrown`'s type and
/// message, else the outcome.
fn failure(outcome: &[u8], thrown: Option<Thrown<'_>>) -> Box<Failure> {
    let (kind, message) = thrown.unwrap_or((None, &[]));
    let kind = kind.map_or_else(|| errors::outcome_name(outcome), errors::type_name);
    Box::new(Failure {
        kind: kind.into(),
        message: errors::message(message).into(),
    })
}

/// The invocation a `Span` describes, or `None` for any other span: only the
/// span of a whole invocation has an outcome.
fn invocation(span: &[u8], worker: usize) -> Result<Option<Invocation>, Malformed> {
    let (mut start, mut end, mut has_parent) = (0, 0, false);
    let (mut outcome, mut status, mut handler) = (None, None, &[][..]);
    // workerd records exceptions in the order they were thrown and marks
    // none as the one that ended the invocation: the last one is taken.
    let mut thrown = None;
    fields(span, |number, field| {
        match number {
            4 => has_parent = field.bytes()?.iter().any(|&byte| byte != 0),
            7 => start = field.fixed64()?,
            8 => end = field.fixed64()?,
            9 => match attribute(field.bytes()?)? {
                (b"cloudflare.outcome", Value::String(value)) => outcome = Some(value),
                (b"cloudflare.handler_type", Value::String(value)) => handler = value,
                (b"http.response.status_code", Value::Int(code)) => {
                    status = u16::try_from(code)
                        .ok()
                        .filter(|code| (100..600).contains(code));
                }
                _ => {}
            },
            11 => thrown = exception(field.bytes()?)?.or(thrown),
            _ => {}
        }
        Ok(())
    })?;
    let Some(outcome) = outcome else {
        return Ok(None);
    };
    let ok = outcome == b"ok";
    let trigger = match handler {
        // The router is not traced, so a request from outside has no parent
        // span, and one over a binding does.
        b"fetch" if !has_parent => Trigger::Http,
        b"fetch" | b"jsrpc" => Trigger::Service,
        b"queue" => Trigger::Queue,
        b"scheduled" => Trigger::Cron,
        _ => Trigger::Other,
    };
    Ok(Some(Invocation {
        worker,
        trigger,
        status,
        ok,
        ended_ms: end / 1_000_000,
        duration_us: end.saturating_sub(start) / 1_000,
        error: (!ok).then(|| failure(outcome, thrown)),
    }))
}

/// The invocations of the Workers named in `workers` that the request `body`
/// reports.
pub fn decode(body: &[u8], workers: &[String]) -> Result<Vec<Invocation>, Malformed> {
    let mut invocations = Vec::new();
    let mut spans = 0;
    fields(body, |number, field| {
        if number != 1 {
            return Ok(());
        }
        let resource_spans = field.bytes()?;
        let worker = service_name(resource_spans)?
            .and_then(|name| workers.iter().position(|worker| worker.as_bytes() == name));
        fields(resource_spans, |number, field| {
            if number != 2 {
                return Ok(());
            }
            fields(field.bytes()?, |number, field| {
                if number != 2 {
                    return Ok(());
                }
                spans += 1;
                if spans > MAX_SPANS {
                    return Err(Malformed);
                }
                let span = field.bytes()?;
                if let Some(worker) = worker {
                    invocations.extend(invocation(span, worker)?);
                }
                Ok(())
            })
        })
    })?;
    Ok(invocations)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    fn varint_bytes(mut value: u64, out: &mut Vec<u8>) {
        while value >= 0x80 {
            out.push(value as u8 | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
    }

    pub(crate) fn bytes(number: u64, value: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        varint_bytes(number << 3 | 2, &mut out);
        varint_bytes(value.len() as u64, &mut out);
        out.extend_from_slice(value);
        out
    }

    fn fixed64(number: u64, value: u64) -> Vec<u8> {
        let mut out = vec![(number << 3 | 1) as u8];
        out.extend_from_slice(&value.to_le_bytes());
        out
    }

    fn string(key: &str, value: &str) -> Vec<u8> {
        [
            bytes(1, key.as_bytes()),
            bytes(2, &bytes(1, value.as_bytes())),
        ]
        .concat()
    }

    fn int(key: &str, value: u64) -> Vec<u8> {
        let mut any = vec![3 << 3];
        varint_bytes(value, &mut any);
        [bytes(1, key.as_bytes()), bytes(2, &any)].concat()
    }

    fn span(parent: &[u8], attributes: &[Vec<u8>]) -> Vec<u8> {
        let mut span = [
            bytes(1, &[1; 16]),
            bytes(2, &[2; 8]),
            bytes(4, parent),
            bytes(5, b"GET"),
            fixed64(7, 1_000_000_000),
            fixed64(8, 1_002_500_000),
        ]
        .concat();
        for attribute in attributes {
            span.extend(bytes(9, attribute));
        }
        span
    }

    pub(crate) fn request(service: &str, spans: &[Vec<u8>]) -> Vec<u8> {
        let resource = bytes(1, &string("service.name", service));
        let mut scope = Vec::new();
        for span in spans {
            scope.extend(bytes(2, span));
        }
        bytes(1, &[bytes(1, &resource), bytes(2, &scope)].concat())
    }

    pub(crate) fn fetch(parent: &[u8]) -> Vec<u8> {
        span(
            parent,
            &[
                string("cloudflare.handler_type", "fetch"),
                string("url.full", "http://shop/secret"),
                int("http.response.status_code", 503),
                string("cloudflare.outcome", "ok"),
            ],
        )
    }

    fn workers() -> Vec<String> {
        vec!["api".into(), "shop".into()]
    }

    fn decoded(body: &[u8]) -> Vec<Invocation> {
        decode(body, &workers()).expect("a well-formed request")
    }

    #[test]
    fn reads_an_invocation_span() {
        assert_eq!(
            decoded(&request("shop", &[fetch(&[])])),
            [Invocation {
                worker: 1,
                trigger: Trigger::Http,
                status: Some(503),
                ok: true,
                ended_ms: 1002,
                duration_us: 2500,
                error: None,
            }]
        );
    }

    #[test]
    fn tells_the_triggers_apart() {
        for (handler, parent, trigger) in [
            ("fetch", &[][..], Trigger::Http),
            ("fetch", &[0; 8], Trigger::Http),
            ("fetch", &[7; 8], Trigger::Service),
            ("jsrpc", &[7; 8], Trigger::Service),
            ("queue", &[7; 8], Trigger::Queue),
            ("scheduled", &[7; 8], Trigger::Cron),
            ("alarm", &[], Trigger::Other),
            ("something new", &[], Trigger::Other),
        ] {
            let span = span(
                parent,
                &[
                    string("cloudflare.handler_type", handler),
                    string("cloudflare.outcome", "exception"),
                ],
            );
            let invocations = decoded(&request("api", &[span]));
            assert_eq!(invocations[0].trigger, trigger, "{handler} {parent:?}");
            assert_eq!((invocations[0].ok, invocations[0].status), (false, None));
        }
    }

    fn exception_event(kind: &str, message: &str) -> Vec<u8> {
        [
            bytes(2, b"exception"),
            bytes(3, &string("exception.type", kind)),
            bytes(3, &string("exception.message", message)),
            bytes(3, &string("exception.stacktrace", "    at secretFrame")),
        ]
        .concat()
    }

    fn failed(outcome: &str, events: &[Vec<u8>]) -> Option<(String, String)> {
        let mut span = span(&[], &[string("cloudflare.outcome", outcome)]);
        for event in events {
            span.extend(bytes(11, event));
        }
        let invocation = decoded(&request("shop", &[span])).remove(0);
        let error = invocation.error?;
        Some((error.kind.into(), error.message.into()))
    }

    #[test]
    fn a_failed_invocation_has_the_type_and_cleaned_message_of_its_last_exception() {
        let pair = |kind: &str, message: &str| Some((kind.to_owned(), message.to_owned()));
        let first = exception_event("RangeError", "first");
        let last = exception_event("TypeError", "no user 'bob' in row 7");
        let events = [first.clone(), last, bytes(2, b"something else")];
        assert_eq!(
            failed("exception", &events),
            pair("TypeError", "no user <text> in row <number>")
        );
        // An exception of a caught rejection did not fail an `ok` invocation.
        assert_eq!(failed("ok", std::slice::from_ref(&first)), None);
        assert_eq!(
            failed("exception", &[exception_event("Bob's token", "m")]),
            pair("other", "m")
        );
        assert_eq!(failed("exceededCpu", &[]), pair("exceededCpu", ""));
        assert_eq!(failed("exception", &[]), pair("exception", ""));
        assert_eq!(failed("made up", &[]), pair("other", ""));
        let untyped = bytes(2, b"exception");
        assert_eq!(failed("canceled", &[untyped]), pair("canceled", ""));
    }

    #[test]
    fn counts_only_invocations_of_the_apps_workers() {
        let subrequest = span(&[7; 8], &[int("http.response.status_code", 200)]);
        assert_eq!(decoded(&request("shop", &[subrequest])), []);
        assert_eq!(decoded(&request("__organism-queues", &[fetch(&[])])), []);
        assert_eq!(decoded(&request("shop-assets", &[fetch(&[])])), []);
        // No resource names a service.
        let nameless = bytes(1, &bytes(2, &bytes(2, &fetch(&[]))));
        assert_eq!(decoded(&nameless), []);
        // The resource may follow its spans.
        let resource = bytes(1, &bytes(1, &string("service.name", "shop")));
        let late = bytes(1, &[bytes(2, &bytes(2, &fetch(&[]))), resource].concat());
        assert_eq!(decoded(&late).len(), 1);
        let both = [
            request("shop", &[fetch(&[])]),
            request("api", &[fetch(&[])]),
        ]
        .concat();
        let workers: Vec<_> = decoded(&both).iter().map(|one| one.worker).collect();
        assert_eq!(workers, [1, 0]);
    }

    #[test]
    fn a_status_outside_http_is_none() {
        for code in [0, 99, 600, 65_536 + 200, u64::MAX] {
            let span = span(
                &[],
                &[
                    int("http.response.status_code", code),
                    string("cloudflare.outcome", "ok"),
                ],
            );
            assert_eq!(decoded(&request("shop", &[span]))[0].status, None, "{code}");
        }
    }

    #[test]
    fn refuses_truncated_input() {
        let whole = request("shop", &[fetch(&[])]);
        for length in 1..whole.len() {
            assert_eq!(
                decode(&whole[..length], &workers()),
                Err(Malformed),
                "{length}"
            );
        }
    }

    #[test]
    fn refuses_hostile_lengths_and_encodings() {
        for body in [
            // A length past the end, and one past `usize`.
            &[0x0a, 0x7f][..],
            &[0x0a, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01],
            // A varint that never ends, and one that is too long.
            &[0x80; 3],
            &[0xff; 32],
            // Field 0, and groups and the unused wire types.
            &[0x00, 0x00],
            &[0x0b],
            &[0x0c],
            &[0x0e],
            &[0x0f],
            // Short fixed values.
            &[0x09, 1, 2, 3],
            &[0x0d, 1],
            // `resource_spans` as a number.
            &[0x08, 0x01],
        ] {
            assert_eq!(decode(body, &workers()), Err(Malformed), "{body:?}");
        }
    }

    #[test]
    fn steps_over_deeply_nested_values() {
        // An array value in an array value, far deeper than any stack.
        let mut nested = bytes(1, b"leaf");
        for _ in 0..100_000 {
            if nested.len() > 1 << 20 {
                break;
            }
            nested = bytes(5, &bytes(1, &nested));
        }
        let span = span(
            &[],
            &[
                [bytes(1, b"url.full"), bytes(2, &nested)].concat(),
                string("cloudflare.outcome", "ok"),
            ],
        );
        assert_eq!(decoded(&request("shop", &[span])).len(), 1);
    }

    #[test]
    fn refuses_more_spans_than_a_batch_may_hold() {
        let spans = vec![fetch(&[]); MAX_SPANS];
        assert_eq!(decoded(&request("shop", &spans)).len(), MAX_SPANS);
        let spans = vec![Vec::new(); MAX_SPANS + 1];
        assert_eq!(
            decode(&request("other", &spans), &workers()),
            Err(Malformed)
        );
    }
}
