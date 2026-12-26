# Request retries

The OpenAI Responses and loopback replay clients make one transfer per model call.
The Driver supplies the budget and delay. The turn loop reads the same error words
as Python (`waing/coding_agent/session_turns.py:691–697` and
`session_types.py:_RETRYABLE_ERROR_MARKERS`). Provider limit markers win.
Retry-After remains informational. An eligible failure can make up to 1 + budget
requests. A timeout or a completed transfer without a terminal stream event may
repeat a request the provider already ran. The failed attempt never dispatches
tools. Only the accepted answer can run its tool calls.

Two intentional differences from the Python word match apply before the loop
reads any text. The SDK sets the existing `retryable` field to false for

- a complete 400, 401 or 403, even if the provider mentions a temporary error
- a cut transfer (`Cause::Cut`, A22), even if its received or expected byte
  count contains a marker such as 429, 500 or 503.

The diagnostic retains the byte counts. Timeouts carry their own cause and
remain eligible. The loop consumes the field before saving the message.
The transport does not schedule a retry.

The prepared exchange helper retains the two different-request recoveries in
`waing/ai/providers/stream_recovery.py:221–235`. It can lower the output limit
after overflow and refetch a withheld empty stream without streaming. Neither
recovery repeats the original request unchanged.

Offline tests in `retry_contract.rs` count requests for both SDK and Driver
entry points at budgets 0, 1 and 2. `retry_words.rs` checks the typed field
before the Driver consumes it.
