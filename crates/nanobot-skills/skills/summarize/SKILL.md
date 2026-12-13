---
name: summarize
description: Summarize or extract text from a URL, a podcast, a video or a local file. Use for "summarise this", "what is this podcast about", or when a transcript is needed.
requires:
  bins: [summarize]
---

# Summarize

The `summarize` CLI handles URLs, podcasts, videos and local files, and it
picks the right extractor for each.

```
summarize <url>
summarize --extract <url>
summarize --extract-text <url>
summarize <local-file>
```

- The default is a summary.
- `--extract` gets the underlying text — for an article, the body; for a
  podcast, the transcript.
- `--extract-text` is the same but as plain text, without the formatting.

## When to use it

- "Summarise this link" — the default.
- "What is this podcast about?" — a podcast URL.
- "Transcribe this video" — a video URL; `summarize` pulls the captions when
  they exist and falls back to transcription when they do not.
- "What does this file say?" — a local path.

## When not to use it

For a page that is mostly text already, `web_fetch` is one call and gives
the text directly. `summarize` earns its keep when the content needs
extraction: a transcript, a video, a page behind a reader mode.

## Output

`summarize` prints to stdout. Quote the summary rather than describing it,
and keep the source URL in the reply — the user will want to click through.

If it fails, read the error. A missing binary is different from an
unsupported URL, and the user can do something about the first and not the
second.
