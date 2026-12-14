// C ABI of the Rust core (core/src/ffi.rs).
#ifndef FERRY_BRIDGING_H
#define FERRY_BRIDGING_H
typedef void (*ferry_event_cb)(const char *json);
char *ferry_start(const char *config_json, ferry_event_cb cb);
char *ferry_call(const char *request_json);
void ferry_free(char *p);
#endif
