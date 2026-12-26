#include <curl/curl.h>

// One JSON POST. No ambient proxies, redirects, .netrc, cookies or diagnostic output.
// A provider origin is HTTPS with full certificate checks; a loopback fake is plain
// HTTP on 127.0.0.1, and every connection is forced there whatever the URL says.
int bots_http_init(void) { return curl_global_init(CURL_GLOBAL_DEFAULT); }
extern size_t bots_http_write(char *, size_t, size_t, void *);

#define SET(option, value) if (curl_easy_setopt(easy, option, value) != CURLE_OK) goto done
// Returns the curl result (-1 when the transfer could not be set up). *status is the
// HTTP status, 0 when none arrived. *sent is 1 once any request byte left this process.
int bots_http_post(const char *url, const char *connect_to, const char *body, long timeout,
                   long *status, int *sent, void *ctx) {
    *status = 0;
    *sent = 0;
    CURL *easy = curl_easy_init();
    if (!easy) return -1;
    int result = -1;
    struct curl_slist *headers = NULL, *route = NULL;
    const char *values[] = {"Content-Type: application/json", "Accept: application/json", "Expect:"};
    for (size_t i = 0; i < 3; ++i) {
        struct curl_slist *next = curl_slist_append(headers, values[i]);
        if (!next) goto done;
        headers = next;
    }
    SET(CURLOPT_URL, url);
    if (connect_to) {
        route = curl_slist_append(NULL, connect_to);
        if (!route) goto done;
        SET(CURLOPT_CONNECT_TO, route);
        SET(CURLOPT_PROTOCOLS_STR, "http");
    } else {
        SET(CURLOPT_PROTOCOLS_STR, "https");
        SET(CURLOPT_SSL_VERIFYPEER, 1L);
        SET(CURLOPT_SSL_VERIFYHOST, 2L);
    }
    SET(CURLOPT_FOLLOWLOCATION, 0L);
    // HTTP/1.1 only, so the request-size test below has one meaning.
    SET(CURLOPT_HTTP_VERSION, (long)CURL_HTTP_VERSION_1_1);
    SET(CURLOPT_NETRC, (long)CURL_NETRC_IGNORED);
    SET(CURLOPT_PROXY, "");
    SET(CURLOPT_NOPROXY, "*");
    SET(CURLOPT_NOSIGNAL, 1L);
    SET(CURLOPT_TIMEOUT, timeout);
    SET(CURLOPT_CONNECTTIMEOUT, 10L);
    SET(CURLOPT_HTTPHEADER, headers);
    SET(CURLOPT_POSTFIELDS, body);
    SET(CURLOPT_WRITEFUNCTION, bots_http_write);
    SET(CURLOPT_WRITEDATA, ctx);
    result = curl_easy_perform(easy);
    curl_easy_getinfo(easy, CURLINFO_RESPONSE_CODE, status);
    curl_off_t uploaded = 0;
    long request = 0;
    curl_easy_getinfo(easy, CURLINFO_REQUEST_SIZE, &request);
    curl_easy_getinfo(easy, CURLINFO_SIZE_UPLOAD_T, &uploaded);
    *sent = request > 0 || uploaded > 0;
done:
    curl_easy_cleanup(easy);
    curl_slist_free_all(headers);
    curl_slist_free_all(route);
    return result;
}
