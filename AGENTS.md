# AI agent instructions

The line-wrap limit is defined by `max_width` in `rustfmt.toml` and is currently 120 characters. Generated text must not
be hard-wrapped until the configured limit would be exceeded; wrap at a word boundary to keep lines within that limit.

Write tests in Arrange, Act, Assert (AAA) format, marking each section with the following lowercase comments:

```rust
// arrange

// act

// assert
```
