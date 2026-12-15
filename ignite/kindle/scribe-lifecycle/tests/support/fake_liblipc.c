/*
 * Test-only stand-in for the Kindle's liblipc (FT.5B.2b host lifecycle tests).
 *
 * Implements just the symbols scribe-lifecycle loads. A control thread plays the role of the
 * LIPC dispatch thread: it follows the file named by FAKE_LIPC_CTL and, for each new line,
 *   prop NAME VALUE              calls the registered setter (appmgrd load/go/pause/unload)
 *   event SOURCE NAME INT|-      calls the subscribed callback; INT is the event's int param
 * Property writes by the host (acknowledgements, runresult) are appended to FAKE_LIPC_LOG.
 * Callbacks run one at a time on that thread, as on the device.
 */
#define _GNU_SOURCE
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

typedef int LIPCcode;
typedef LIPCcode (*prop_cb)(void *lipc, const char *property, void *value, void *data);
typedef LIPCcode (*event_cb)(void *lipc, const char *name, void *event, void *data);

struct fake_event { int has_int; int value; };

#define MAX_ENTRIES 32
static struct { char name[128]; prop_cb setter; void *data; } props[MAX_ENTRIES];
static int prop_count;
static struct { char source[128]; char name[128]; event_cb cb; void *data; } subs[MAX_ENTRIES];
static int sub_count;
static pthread_mutex_t table_lock = PTHREAD_MUTEX_INITIALIZER;
static int handle_token;
static pthread_t control_thread;
static int control_started;

static void record(const char *line) {
    const char *path = getenv("FAKE_LIPC_LOG");
    if (!path) return;
    FILE *f = fopen(path, "a");
    if (!f) return;
    fprintf(f, "%s\n", line);
    fclose(f);
}

static void dispatch(char *line) {
    char *save = NULL;
    char *kind = strtok_r(line, " \n", &save);
    if (!kind) return;
    if (strcmp(kind, "prop") == 0) {
        char *name = strtok_r(NULL, " \n", &save);
        char *value = strtok_r(NULL, "\n", &save);
        if (!name) return;
        prop_cb cb = NULL; void *data = NULL;
        pthread_mutex_lock(&table_lock);
        for (int i = 0; i < prop_count; i++)
            if (strcmp(props[i].name, name) == 0) { cb = props[i].setter; data = props[i].data; }
        pthread_mutex_unlock(&table_lock);
        if (cb) cb(&handle_token, name, value ? value : "", data);
    } else if (strcmp(kind, "event") == 0) {
        char *source = strtok_r(NULL, " \n", &save);
        char *name = strtok_r(NULL, " \n", &save);
        char *param = strtok_r(NULL, " \n", &save);
        if (!source || !name) return;
        struct fake_event event = {0, 0};
        if (param && strcmp(param, "-") != 0) { event.has_int = 1; event.value = atoi(param); }
        event_cb cb = NULL; void *data = NULL;
        pthread_mutex_lock(&table_lock);
        for (int i = 0; i < sub_count; i++)
            if (strcmp(subs[i].source, source) == 0 && strcmp(subs[i].name, name) == 0) {
                cb = subs[i].cb; data = subs[i].data;
            }
        pthread_mutex_unlock(&table_lock);
        if (cb) cb(&handle_token, name, &event, data);
    }
}

static void *control_loop(void *unused) {
    (void)unused;
    const char *path = getenv("FAKE_LIPC_CTL");
    long offset = 0;
    char line[512];
    for (;;) {
        FILE *f = path ? fopen(path, "r") : NULL;
        if (f) {
            if (fseek(f, offset, SEEK_SET) == 0) {
                while (fgets(line, sizeof line, f)) {
                    if (line[strlen(line) - 1] != '\n') break; /* incomplete: reread later */
                    offset += (long)strlen(line);
                    dispatch(line);
                }
            }
            fclose(f);
        }
        usleep(20000);
    }
    return NULL;
}

void *LipcOpenEx(const char *service, LIPCcode *code) {
    (void)service;
    if (code) *code = 0;
    if (!control_started) {
        control_started = 1;
        pthread_create(&control_thread, NULL, control_loop, NULL);
        pthread_detach(control_thread);
    }
    return &handle_token;
}

void LipcClose(void *lipc) { (void)lipc; }

LIPCcode LipcRegisterStringProperty(void *lipc, const char *name, prop_cb getter, prop_cb setter,
                                    void *data) {
    (void)lipc; (void)getter;
    pthread_mutex_lock(&table_lock);
    if (prop_count < MAX_ENTRIES) {
        snprintf(props[prop_count].name, sizeof props[0].name, "%s", name);
        props[prop_count].setter = setter;
        props[prop_count].data = data;
        prop_count++;
    }
    pthread_mutex_unlock(&table_lock);
    return 0;
}

LIPCcode LipcSetStringProperty(void *lipc, const char *service, const char *property,
                               const char *value) {
    (void)lipc;
    char line[640];
    snprintf(line, sizeof line, "set %s %s %s", service, property, value);
    record(line);
    return 0;
}

const char *LipcGetErrorString(LIPCcode code) { (void)code; return "fake liblipc error"; }

LIPCcode LipcSubscribeExt(void *lipc, const char *source, const char *name, event_cb cb,
                          void *data) {
    (void)lipc;
    pthread_mutex_lock(&table_lock);
    if (sub_count < MAX_ENTRIES) {
        snprintf(subs[sub_count].source, sizeof subs[0].source, "%s", source);
        snprintf(subs[sub_count].name, sizeof subs[0].name, "%s", name);
        subs[sub_count].cb = cb;
        subs[sub_count].data = data;
        sub_count++;
    }
    pthread_mutex_unlock(&table_lock);
    return 0;
}

LIPCcode LipcGetStringProperty(void *lipc, const char *service, const char *property,
                               char **value) {
    (void)lipc; (void)service; (void)property;
    *value = strdup("active");
    return 0;
}

void LipcFreeString(char *value) { free(value); }

LIPCcode LipcGetIntParam(void *event, int *value) {
    struct fake_event *e = event;
    if (!e || !e->has_int) return 1;
    *value = e->value;
    return 0;
}
