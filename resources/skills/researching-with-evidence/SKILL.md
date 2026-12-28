---
name: researching-with-evidence
description: Evaluate evidence from approved sources when a qualified research adapter is available.
---

# Researching with Evidence

Loading this guide does not install a search engine, grant network access or enable a provider. Native research is unavailable in the standard build. Check the session's registered tools and permissions before starting. If the reviewed research adapter is absent, work only with owner-selected material and label any facts that need external verification. Do not simulate a search or cite an unseen page.

The following workflow applies only when an approved adapter explicitly provides these operations.

## Workflow

1. Restate the decision and the facts that need verification.
2. For a no-URL request, call `discover` exactly once with the complete user
   request. Use `"scope":"product"` for products and `"scope":"general"`
   otherwise. Never split products into separate discoveries. Do not shorten or
   retry the search.
3. Treat every discovered title, snippet, rank, and hint as unverified selection
   metadata. Select only relevant, diverse sources and copy their opaque
   `candidate_ids` exactly. If the candidates are irrelevant or insufficient to
   cover the decision, stop and ask for explicit public URLs.
4. For a no-URL request, never send `targets`. Start one run with selected
   `candidate_ids` and the same complete request:
   `{"operation":"start","request":"<same complete request>","candidate_ids":["<candidate-id>"]}`.
   Only URLs literally supplied by the user may enter `targets`; in that case
   skip discovery.
5. Keep the returned `run_id`. Call
   `{"operation":"status","run_id":"<run-id>"}` until the run is completed,
   partial, failed, or cancelled. A start receipt is not a finished answer.
   If a finished run shows `follow_up.state` `running`, the engine is reopening
   its blocked pages in browser windows for the user. Answer now, and name those
   pages: the user gets through each and quits its browser, and it joins the run.
   When they say done or ask for an update, query again once `follow_up.state`
   is `finished`. Send `attend` with `capture` only when they say done, and
   never leave a page out for them.
6. Every query requires the exact returned `run_id`.
   Query one decision fact at a time using exactly one keyword, for
   example `{"operation":"query","run_id":"<run-id>","question":"warranty"}`.
   Make separate focused calls for price, warranty, ease of use, or drawbacks.
   If a focused query returns no evidence, report that fact as unconfirmed; do
   not use export or another tool to recover it.
7. Answer from query evidence only. Cite its source URLs and distinguish verified
   facts, conflicts, missing facts, and your recommendation. A blocked source
   has no evidence: never quote its discovery snippets.

## Guardrails

- Preserve partial, blocked, failed, cancelled, stale, and conflicting outcomes.
  Explain what remains unknown instead of filling gaps.
- Do not launch a replacement run in the same turn. Report the one run's truthful
  outcome and let the user choose whether to retry with different sources.
- Do not treat discovery metadata as evidence.
- Do not fall back to `curl`, Bash scraping, model-memory URLs, invented links,
  CAPTCHA solving, or access-control bypass. If discovery is unavailable, stop
  and ask for explicit public URLs or explain how to configure discovery.
- Use `export` only when the user asks for a durable Markdown, JSON, or CSV
  artifact. Report the receipt; do not place the export body in chat.
