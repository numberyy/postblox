use std::hint::black_box;

use criterion::{criterion_group, criterion_main, Criterion};
use postblox_mail::parser::parse;

const SIMPLE_TEXT: &[u8] = include_bytes!("../tests/fixtures/simple_text.eml");
const MULTIPART: &[u8] = include_bytes!("../tests/fixtures/multipart.eml");
const ATTACHMENT_MULTIPART: &[u8] = include_bytes!("../tests/fixtures/attachment_multipart.eml");

fn bench_parser(c: &mut Criterion) {
    let mut group = c.benchmark_group("parse");
    let fixtures = [
        ("simple_text", SIMPLE_TEXT),
        ("multipart", MULTIPART),
        ("attachment", ATTACHMENT_MULTIPART),
    ];

    for (name, fixture) in fixtures {
        group.bench_with_input(name, fixture, |b, input| {
            b.iter(|| parse(black_box(input)).expect("fixture parses"));
        });
    }
    group.finish();
}

criterion_group!(benches, bench_parser);
criterion_main!(benches);
