#include <curl/curl.h>
#include <stddef.h>

// The libcurl boundary of the one provider transport (src/transport.rs). It
// sets options, runs one transfer and hands raw header lines and body bytes to
// Rust. It decides nothing: Rust reads the facts and gives the verdict.
//
// Each header line goes to Rust with the status libcurl itself read for that
// response. Nothing else reads a status line: libcurl frames and delivers the body
// from its own reading, so a second reading could only disagree with it.
//
// Every request: HTTP or HTTPS only, HTTP/1.1 on a fresh connection that is never
// reused, so libcurl never resends it on its own; no ambient proxy, redirect,
// .netrc, cookies or diagnostic output; TLS 1.2 or later with the peer and host
// verified. A payload makes it a POST of exactly `size` bytes; none makes it a GET.

// transport.rs relies on these values.
_Static_assert(CURLE_OK == 0, "CURLE_OK");
_Static_assert(CURLE_COULDNT_RESOLVE_HOST == 6, "CURLE_COULDNT_RESOLVE_HOST");
_Static_assert(CURLE_COULDNT_CONNECT == 7, "CURLE_COULDNT_CONNECT");
_Static_assert(CURLE_OPERATION_TIMEDOUT == 28, "CURLE_OPERATION_TIMEDOUT");
_Static_assert(CURLE_SSL_CONNECT_ERROR == 35, "CURLE_SSL_CONNECT_ERROR");
_Static_assert(CURLE_PEER_FAILED_VERIFICATION == 60, "CURLE_PEER_FAILED_VERIFICATION");
_Static_assert(sizeof(curl_off_t) == 8, "curl_off_t is i64 in Rust");

typedef size_t (*header_fn)(void *ctx, long status, const char *bytes, size_t size);
typedef size_t (*sink_fn)(void *ctx, const char *bytes, size_t size);
typedef int (*progress_fn)(void *ctx, curl_off_t downloaded, curl_off_t uploaded);
struct callbacks {
    CURL *easy;
    void *ctx;
    header_fn header;
    sink_fn body;
    progress_fn progress;
};

static size_t header(char *bytes, size_t size, size_t count, void *userdata) {
    struct callbacks *c = userdata;
    long status = 0;
    if (curl_easy_getinfo(c->easy, CURLINFO_RESPONSE_CODE, &status) != CURLE_OK) status = 0;
    return c->header(c->ctx, status, bytes, size * count);
}
static size_t body(char *bytes, size_t size, size_t count, void *userdata) {
    struct callbacks *c = userdata;
    return c->body(c->ctx, bytes, size * count);
}
static int progress(void *userdata, curl_off_t download_total, curl_off_t downloaded,
                    curl_off_t upload_total, curl_off_t uploaded) {
    (void)download_total; (void)upload_total;
    struct callbacks *callbacks = userdata;
    return callbacks->progress(callbacks->ctx, downloaded, uploaded);
}

int waing_http_init(void) { return curl_global_init(CURL_GLOBAL_DEFAULT); }

// Returns the libcurl result. `performed` is 1 once the transfer was started,
// `pretransfer_us` is libcurl's request-phase timer, or -1 when unknown, and
// `os_errno` is the system's error number of a failed connect, or 0.
#define SET(option, value) if ((result = curl_easy_setopt(easy, option, value)) != CURLE_OK) goto done
int waing_http_send(const char *url, const char *const *lines, size_t count, const char *payload,
                     curl_off_t size, long connect, long stall, long total, void *ctx,
                     header_fn on_header, sink_fn on_body, progress_fn on_progress,
                     int *performed, curl_off_t *pretransfer_us, long *os_errno) {
    CURLcode result = CURLE_FAILED_INIT;
    struct curl_slist *headers = NULL;
    *performed = 0;
    *pretransfer_us = -1;
    *os_errno = 0;
    CURL *easy = curl_easy_init();
    if (!easy) return (int)result;
    struct callbacks callbacks = {easy, ctx, on_header, on_body, on_progress};
    for (size_t i = 0; i < count; ++i) {
        struct curl_slist *next = curl_slist_append(headers, lines[i]);
        if (!next) {
            result = CURLE_OUT_OF_MEMORY;
            goto done;
        }
        headers = next;
    }
    SET(CURLOPT_URL, url);
#if LIBCURL_VERSION_NUM >= 0x075500
    SET(CURLOPT_PROTOCOLS_STR, "http,https");
#else
    SET(CURLOPT_PROTOCOLS, (long)(CURLPROTO_HTTP | CURLPROTO_HTTPS));
#endif
    SET(CURLOPT_PROXY, "");
    SET(CURLOPT_NOSIGNAL, 1L);
    SET(CURLOPT_SSL_VERIFYPEER, 1L);
    SET(CURLOPT_SSL_VERIFYHOST, 2L);
    SET(CURLOPT_SSLVERSION, (long)CURL_SSLVERSION_TLSv1_2);
    SET(CURLOPT_HTTP_VERSION, (long)CURL_HTTP_VERSION_1_1);
    SET(CURLOPT_FRESH_CONNECT, 1L);
    SET(CURLOPT_FORBID_REUSE, 1L);
    SET(CURLOPT_FOLLOWLOCATION, 0L);
    if (stall > 0) {
        // Silence ends a stream; a long, healthy one keeps going up to the total.
        SET(CURLOPT_LOW_SPEED_LIMIT, 1L);
        SET(CURLOPT_LOW_SPEED_TIME, stall);
    }
    SET(CURLOPT_TIMEOUT_MS, total);
    SET(CURLOPT_CONNECTTIMEOUT, connect);
    SET(CURLOPT_HTTPHEADER, headers);
    if (payload) {
        // The size is set first: the bytes may hold a zero.
        SET(CURLOPT_POSTFIELDSIZE_LARGE, size);
        SET(CURLOPT_POSTFIELDS, payload);
    } else {
        SET(CURLOPT_HTTPGET, 1L);
    }
    SET(CURLOPT_HEADERFUNCTION, header);
    SET(CURLOPT_HEADERDATA, &callbacks);
    SET(CURLOPT_WRITEFUNCTION, body);
    SET(CURLOPT_WRITEDATA, &callbacks);
    SET(CURLOPT_NOPROGRESS, 0L);
    SET(CURLOPT_XFERINFOFUNCTION, progress);
    SET(CURLOPT_XFERINFODATA, &callbacks);
    *performed = 1;
    result = curl_easy_perform(easy);
    if (curl_easy_getinfo(easy, CURLINFO_PRETRANSFER_TIME_T, pretransfer_us) != CURLE_OK)
        *pretransfer_us = -1;
    if (curl_easy_getinfo(easy, CURLINFO_OS_ERRNO, os_errno) != CURLE_OK) *os_errno = 0;
done:
    curl_easy_cleanup(easy);
    curl_slist_free_all(headers);
    return (int)result;
}
