#define _POSIX_C_SOURCE 200809L
#include "syntra_go.h"
#include <assert.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <string.h>
#include <time.h>

_Static_assert(sizeof(uint64_t) == 8 && sizeof(uint32_t) == 4, "close report integer ABI");
_Static_assert(sizeof(uintptr_t) == sizeof(void *), "close report word ABI");
_Static_assert(sizeof(syntra_bytes_t) == 2 * sizeof(uintptr_t) &&
               offsetof(syntra_bytes_t, len) == sizeof(uintptr_t), "close report bytes ABI");
_Static_assert(sizeof(syntra_view_t) == 2 * sizeof(uintptr_t) &&
               offsetof(syntra_view_t, len) == sizeof(uintptr_t), "close report view ABI");

/* Linked to the exact go-tcp artifact by build_contract.py (30s watchdog).
 * RFC 7748 section 6.1 Alice's public test vector, never a deployment key. */
static const uint8_t secret[32] = {
    0x77,0x07,0x6d,0x0a,0x73,0x18,0xa5,0x7d,0x3c,0x16,0xc1,0x72,0x51,0xb2,0x66,0x45,
    0xdf,0x4c,0x2f,0x87,0xeb,0xc0,0x99,0x2a,0xb1,0x77,0xfb,0xa5,0x1d,0xb9,0x2c,0x2a
};
static const uint8_t pin[32] = {
    0x85,0x20,0xf0,0x09,0x89,0x30,0xa7,0x54,0x74,0x8b,0x7d,0xdc,0xb4,0x3e,0xf7,0x5a,
    0x0d,0xbf,0x3a,0x0d,0x26,0x38,0x1a,0xf4,0xeb,0xa4,0xa9,0x8e,0xaa,0x9b,0x4e,0x6a
};
static const uint8_t ak[32] = {42}, handle[8] = {9}, zeros[32] = {0};
#define BUF(a) (syntra_view_t){(const uint8_t *)(a),sizeof(a)}
#define STR(s) (syntra_view_t){(const uint8_t *)(s),sizeof(s)-1}
#define OK(expr) assert((expr) == SYNTRA_OK)
#define ECHO "/test.Service/Echo"
#define HOLD "/test.Service/Hold"
static void tick(void) { nanosleep(&(struct timespec){0,1000000}, NULL); }

static void bad_open(syntra_listener_config_t c) {
    syntra_listener_t *h = (syntra_listener_t *)(uintptr_t)1;
    uint16_t port = 1;
    assert(syntra_listener_open(1,&c,&h,&port) == SYNTRA_INVALID && !h && !port);
}
static void client_close(syntra_managed_t *c, uint64_t id) {
    OK(syntra_managed_shutdown(c,id));
    int rc;
    while ((rc = syntra_managed_shutdown_poll(c,id)) == SYNTRA_SHUTDOWN_INCOMPLETE) tick();
    OK(rc);
    OK(syntra_managed_destroy(c,id));
}
static syntra_managed_t *connect_client(syntra_managed_config_t cfg, uint64_t *id, int accept) {
    syntra_managed_t *c;
    OK(syntra_managed_open(1,&cfg,&c,id));
    for (;;) {
        syntra_lane_status_t s;
        OK(syntra_managed_status(c,*id,SYNTRA_MANAGED_INTERACTIVE,&s));
        if (s.state == SYNTRA_MANAGED_READY) { assert(accept && s.generation); return c; }
        if (s.state == SYNTRA_MANAGED_BLOCKED || s.state == SYNTRA_MANAGED_BACKOFF ||
            s.state == SYNTRA_MANAGED_EXHAUSTED) {
            assert(!accept && !s.generation); client_close(c,*id); return NULL;
        }
        tick();
    }
}
static void no_dispatch(syntra_listener_t *h, int expected) {
    uint64_t t = 1;
    syntra_bytes_t m, p;
    assert(syntra_listener_take(h,&t,&m,&p) == expected);
    assert(!t && !m.data && !m.len && !p.data && !p.len);
}
static uint64_t take(syntra_listener_t *h, syntra_view_t method, syntra_view_t payload) {
    uint64_t t;
    syntra_bytes_t m, p;
    int rc;
    while ((rc = syntra_listener_take(h,&t,&m,&p)) == SYNTRA_PENDING) tick();
    OK(rc);
    assert(t && m.len == method.len && !memcmp(m.data,method.data,m.len));
    assert(p.len == payload.len && (p.len ? !memcmp(p.data,payload.data,p.len) : !p.data));
    syntra_free(m.data,m.len); syntra_free(p.data,p.len);
    return t;
}
static syntra_managed_result_t result(syntra_managed_t *c, uint64_t id, uint64_t job) {
    syntra_managed_result_t r;
    int rc;
    while ((rc = syntra_managed_poll(c,id,job,&r)) == SYNTRA_PENDING) tick();
    OK(rc); return r;
}

/* Drive the SDK callbacks over real protected RPCs. The test thread models
 * stopped work by acknowledging each held token, independently of its cookie. */
enum { EARLY, REJECT, FIRST_HELD, LAST_HELD=FIRST_HELD+15, NEVER_START, NEXT, REQUESTS };
static struct {
    _Atomic uint64_t token[REQUESTS];
    atomic_int finished[REQUESTS], dropped;
} callbacks;

static uintptr_t sdk_start(uintptr_t owner, uint64_t id, uint64_t token,
                           syntra_view_t method, syntra_view_t payload) {
    assert(owner == (uintptr_t)&callbacks && !atomic_load(&callbacks.dropped));
    assert(method.len == sizeof(ECHO)-1 && !memcmp(method.data,ECHO,method.len));
    assert(payload.len == 1 && token);
    uint8_t n = payload.data[0];
    assert(n < REQUESTS && n != NEVER_START);
    assert(!atomic_exchange(&callbacks.token[n], token)); /* never replay */
    if (n == REJECT) return 0;
    if (n == EARLY) {
        /* An invalid result must become an empty INTERNAL, even when completion
         * reenters on the start thread before Rust has received the cookie. */
        OK(syntra_sdk_complete(id,token,7,STR("invalid error payload")));
        assert(syntra_sdk_complete(id,token,0,STR("")) == SYNTRA_STALE);
    }
    return (uintptr_t)n+1;
}
static void sdk_finish(uintptr_t cookie) {
    assert(cookie && cookie <= REQUESTS && !atomic_load(&callbacks.dropped));
    assert(!atomic_exchange(&callbacks.finished[cookie-1],1));
}
static void sdk_drop(uintptr_t owner) {
    assert(owner == (uintptr_t)&callbacks && !atomic_exchange(&callbacks.dropped,1));
}
static int32_t probe(uintptr_t rc) { return -(int32_t)rc; }

/* Reentrant close from each worker callback. Keep the last callback in flight
 * until the test observes that another close still cannot report success. */
struct reentrant { uint64_t server; atomic_int finished, dropping, release, returned; };
static uintptr_t close_start(uintptr_t ctx, uint64_t id, uint64_t token,
                             syntra_view_t method, syntra_view_t payload) {
    struct reentrant *r=(struct reentrant *)ctx;
    r->server=id;
    assert(method.len == sizeof(ECHO)-1 && !memcmp(method.data,ECHO,method.len));
    assert(!payload.len && payload.data == NULL);
    assert(syntra_sdk_server_close(id,0,probe) == SYNTRA_SHUTDOWN_INCOMPLETE);
    assert(syntra_sdk_complete(id,token,0,STR("")) == SYNTRA_STALE); /* close initiated */
    return ctx;
}
static void close_finish(uintptr_t ctx) {
    struct reentrant *r=(struct reentrant *)ctx;
    assert(syntra_sdk_server_close(r->server,0,probe) == SYNTRA_SHUTDOWN_INCOMPLETE);
    assert(!atomic_exchange(&r->finished,1));
}
static void close_drop(uintptr_t ctx) {
    struct reentrant *r=(struct reentrant *)ctx;
    assert(atomic_load(&r->finished));
    assert(syntra_sdk_server_close(r->server,0,probe) == SYNTRA_SHUTDOWN_INCOMPLETE);
    assert(!atomic_exchange(&r->dropping,1));
    while (!atomic_load(&r->release)) tick();
    atomic_store(&r->returned,1);
}
static void reentrant_close(syntra_listener_config_t cfg, syntra_managed_config_t client) {
    struct reentrant r={0};
    uint16_t port; uint64_t server, id, job;
    cfg.address=STR("127.0.0.1:0"); cfg.methods=STR(ECHO); cfg.credential=client.credential;
    OK(syntra_sdk_listen(&cfg,(uintptr_t)&r,close_start,close_finish,close_drop,&server,&port));
    char address[32]; snprintf(address,sizeof address,"127.0.0.1:%u",(unsigned)port);
    client.address=(syntra_view_t){(const uint8_t *)address,strlen(address)};
    syntra_managed_t *c=connect_client(client,&id,1);
    OK(syntra_managed_call(c,id,1,STR(ECHO),STR(""),5000,&job));
    while (!atomic_load(&r.dropping)) tick();
    assert(syntra_sdk_server_close(server,21,probe) == SYNTRA_SDK_DEADLINE);
    atomic_store(&r.release,1);
    OK(syntra_sdk_server_close(server,0,probe));
    assert(atomic_load(&r.returned));
    assert(result(c,id,job).grpc_code != 0);
    client_close(c,id);
}

static atomic_int joining;
static int32_t joining_probe(uintptr_t unused) {
    (void)unused;
    atomic_store(&joining,1);
    return 0;
}
static void *join_copy(void *arg) {
    OK(syntra_sdk_server_close(*(uint64_t *)arg,0,joining_probe));
    assert(atomic_load(&callbacks.dropped));
    return NULL;
}
static uint64_t request(syntra_managed_t *c, uint64_t id, uint8_t n, uint32_t ms) {
    uint64_t job;
    OK(syntra_managed_call(c,id,1,STR(ECHO),((syntra_view_t){&n,1}),ms,&job));
    return job;
}

static void sdk_lifecycle(syntra_listener_config_t cfg, syntra_managed_config_t client) {
    uint64_t server, id, id2, jobs[REQUESTS];
    uint16_t port;
    cfg.address=STR("127.0.0.1:0"); cfg.methods=STR(ECHO); cfg.credential=client.credential;
    OK(syntra_sdk_listen(&cfg,(uintptr_t)&callbacks,sdk_start,sdk_finish,sdk_drop,&server,&port));
    assert(server && port);
    char address[32]; snprintf(address,sizeof address,"127.0.0.1:%u",(unsigned)port);
    client.address=cfg.address=(syntra_view_t){(const uint8_t *)address,strlen(address)};
    uint64_t other=server; uint16_t other_port=port;
    assert(syntra_sdk_listen(&cfg,(uintptr_t)&callbacks,sdk_start,sdk_finish,sdk_drop,&other,&other_port)
           == SYNTRA_INTERNAL && !other && !other_port && !atomic_load(&callbacks.dropped));
    syntra_managed_t *c=connect_client(client,&id,1);
    syntra_managed_t *c2=connect_client(client,&id2,1);
    for (int n=EARLY; n <= REJECT; ++n) {
        syntra_managed_result_t r=result(c,id,request(c,id,n,5000));
        assert(r.grpc_code == 13 && !r.data.len);
    }
    while (!atomic_load(&callbacks.finished[EARLY])) tick();
    assert(!atomic_load(&callbacks.finished[REJECT]));

    /* Fill all 16 slots across two peers. One expires after start; cancellation must
     * finish its cookie without freeing its slot for another foreign handler. */
    request(c2,id2,FIRST_HELD,15000);
    while (!atomic_load(&callbacks.token[FIRST_HELD])) tick();
    for (int n=FIRST_HELD+1; n <= LAST_HELD; ++n) {
        jobs[n]=request(c,id,n,n == LAST_HELD ? 800 : 15000);
        while (!atomic_load(&callbacks.token[n])) tick();
    }
    assert(result(c,id,jobs[LAST_HELD]).grpc_code == 4);
    while (!atomic_load(&callbacks.finished[LAST_HELD])) tick();
    assert(result(c2,id2,request(c2,id2,NEVER_START,100)).grpc_code == 4);
    client_close(c2,id2);
    /* Observe retirement on the host before opening a dispatch slot. A local
     * client timeout alone does not prove the host knows a job is cancelled. */
    while (!atomic_load(&callbacks.finished[FIRST_HELD])) tick();
    jobs[NEXT]=request(c,id,NEXT,15000);
    /* A successful ack or STALE both discharge the expired lease. */
    int rc=syntra_sdk_complete(server,atomic_load(&callbacks.token[LAST_HELD]),17,STR(""));
    assert(rc == SYNTRA_OK || rc == SYNTRA_STALE);
    while (!atomic_load(&callbacks.token[NEXT])) tick();

    assert(syntra_sdk_server_close(server,21,probe) == SYNTRA_SDK_DEADLINE);
    for (int n=FIRST_HELD; n <= NEXT; ++n) {
        if (n != NEVER_START) while (!atomic_load(&callbacks.finished[n])) tick();
    }
    assert(syntra_sdk_server_close(server,20,probe) == SYNTRA_SDK_CANCELLED);
    assert(!atomic_load(&callbacks.dropped)); /* cookie finished != handler stopped */
    pthread_t waiter;
    assert(!pthread_create(&waiter,NULL,join_copy,&server));
    while (!atomic_load(&joining)) tick(); /* close is waiting with a live lease */
    for (int n=FIRST_HELD; n <= NEXT; ++n) {
        if (n == NEVER_START || n == LAST_HELD) continue;
        /* INVALID fallback during shutdown acknowledges the token as late. */
        assert(syntra_sdk_complete(server,atomic_load(&callbacks.token[n]),17,STR("")) == SYNTRA_STALE);
    }
    join_copy(&server);
    assert(!pthread_join(waiter,NULL));
    OK(syntra_sdk_server_close(server,0,probe));
    assert(syntra_sdk_complete(server,atomic_load(&callbacks.token[NEXT]),0,STR("")) == SYNTRA_STALE);
    for (int n=FIRST_HELD+1; n <= NEXT; ++n) {
        if (n != NEVER_START && n != LAST_HELD) assert(result(c,id,jobs[n]).grpc_code != 0);
    }
    client_close(c,id);
}

static void fractional_budget(void) {
    syntra_provider_gateway_budget_config_t config = {
        .max_connections = 4, .max_executions = 2, .attempt_idle_ttl_ms = 1000,
    };
    syntra_tcp_fractional_attempt_limits_t rates = {
        .global_micros_per_second = UINT64_C(100000000000), .per_ip_micros_per_second = 10000,
        .global_burst = 2, .per_ip_burst = 1, .max_tracked_ips = 4,
    };
    uint64_t id = 1;
    assert(syntra_sdk_provider_budget_open(&config, &id) == SYNTRA_INVALID && !id);
    id = 1;
    assert(syntra_sdk_provider_budget_open_fractional(&config, NULL, &id) == SYNTRA_INVALID && !id);
    OK(syntra_sdk_provider_budget_open_fractional(&config, &rates, &id));
    assert(id);
    OK(syntra_sdk_provider_budget_close(id));
    rates.global_micros_per_second++;
    assert(syntra_sdk_provider_budget_open_fractional(&config, &rates, &id) == SYNTRA_INVALID && !id);
    rates.global_micros_per_second--;
    config.attempt_limits = (syntra_tcp_attempt_limits_t){2, 2, 1, 1, 4};
    OK(syntra_sdk_provider_budget_open(&config, &id));
    assert(id);
    OK(syntra_sdk_provider_budget_close(id));
    assert(syntra_sdk_provider_budget_open_fractional(&config, &rates, &id) == SYNTRA_INVALID && !id);
}

int main(void) {
    fractional_budget();
    char methods[] = ECHO "\n" HOLD;
    char credential[] = "opaque\0credential";
    syntra_listener_config_t cfg = {
        .address=STR("127.0.0.1:0"), .scope=STR("fixture"), .private_key=BUF(secret),
        .credential=STR(credential), .handle=BUF(handle), .authorization_key=BUF(ak),
        .server_key_id=23, .epoch=17, .methods=STR(methods)
    };
    syntra_listener_t *h;
    uint16_t port;
    assert(syntra_listener_open(0,&cfg,&h,&port) == SYNTRA_ABI_MISMATCH && !h && !port);
    assert(syntra_listener_open(1,NULL,&h,&port) == SYNTRA_INVALID && !h && !port);
    assert(syntra_listener_open(1,&cfg,NULL,&port) == SYNTRA_INVALID);
    assert(syntra_listener_open(1,&cfg,&h,NULL) == SYNTRA_INVALID && !h);
#define BAD(field, value) do { syntra_listener_config_t b=cfg; b.field=(value); bad_open(b); } while (0)
    BAD(address,STR("localhost:0")); BAD(scope,STR("\xff")); BAD(epoch,0);
    BAD(address,STR("[::ffff:0.0.0.0]:0"));
    BAD(authorization_key,BUF(zeros)); BAD(private_key,BUF(zeros)); BAD(handle,STR("short"));
    BAD(handle,((syntra_view_t){NULL,sizeof handle}));
    BAD(credential,STR("")); BAD(credential,((syntra_view_t){NULL,8193}));
    BAD(methods,STR("")); BAD(methods,STR(ECHO "\n")); BAD(methods,STR(ECHO "\n" ECHO));
    BAD(methods,STR(ECHO "\r\n" HOLD)); BAD(methods,STR("*"));
    BAD(methods,((syntra_view_t){NULL,16385}));
    char many[1024]; size_t used = 0;
    for (int i = 0; i < 65; ++i)
        used += (size_t)snprintf(many+used,sizeof many-used,"%s/svc/m%d",i ? "\n" : "",i);
    BAD(methods,((syntra_view_t){(const uint8_t *)many,used}));
    OK(syntra_listener_open(1,&cfg,&h,&port)); assert(h && port);
    char address[32]; snprintf(address,sizeof address,"127.0.0.1:%u",(unsigned)port);
    cfg.address = (syntra_view_t){(const uint8_t *)address, strlen(address)};
    syntra_listener_t *other; uint16_t port2;
    assert(syntra_listener_open(1,&cfg,&other,&port2) == SYNTRA_INTERNAL && !other && !port2);
    assert(!memcmp(credential,"opaque\0credential",sizeof credential));
    memset(credential,0x5a,sizeof credential); /* caller can reuse its own bytes */
    memset(methods,0,sizeof methods); /* server borrowed nothing */
    syntra_managed_config_t client = {
        .address=cfg.address, .scope=cfg.scope, .server_pin=BUF(pin), .credential=STR("opaque\0credential"),
        .mode=SYNTRA_MANAGED_RETURNING, .server_key_id=cfg.server_key_id, .epoch=cfg.epoch,
        .handle=cfg.handle, .authorization_key=cfg.authorization_key
    };
    uint64_t id, job, token;
    syntra_managed_config_t wrong = client; wrong.epoch++;
    connect_client(wrong,&id,0);
    wrong=client; wrong.authorization_key=BUF(pin); connect_client(wrong,&id,0);
    wrong=client; wrong.credential=STR("opaque\0credentiaX"); connect_client(wrong,&id,0);
    no_dispatch(h,SYNTRA_PENDING);
    syntra_managed_t *c=connect_client(client,&id,1);
    OK(syntra_managed_call(c,id,1,STR("/test.Service/echo"),STR(""),2000,&job));
    assert(result(c,id,job).grpc_code == 7); no_dispatch(h,SYNTRA_PENDING);
    OK(syntra_managed_call(c,id,1,STR(ECHO),STR("a\0b"),2000,&job));
    uint64_t unused; syntra_bytes_t unused_method;
    assert(syntra_listener_take(h,&unused,&unused_method,NULL) == SYNTRA_INVALID);
    token=take(h,STR(ECHO),STR("a\0b"));
    uint32_t cancelled;
    OK(syntra_listener_cancelled(h,token,&cancelled)); assert(!cancelled);
    assert(syntra_listener_complete(h,token,1,STR("x")) == SYNTRA_INVALID);
    assert(syntra_listener_complete(h,token,17,STR("")) == SYNTRA_INVALID);
    assert(syntra_listener_complete(h,token,0,(syntra_view_t){NULL,1048449}) == SYNTRA_INVALID);
    OK(syntra_listener_complete(h,token,0,STR("x\0y")));
    syntra_managed_result_t r=result(c,id,job);
    assert(!r.grpc_code && r.data.len == 3 && !memcmp(r.data.data,"x\0y",3));
    syntra_free(r.data.data,r.data.len);
    assert(syntra_listener_complete(h,token,0,STR("")) == SYNTRA_STALE);
    assert(syntra_listener_cancelled(h,token,&cancelled) == SYNTRA_STALE);

    OK(syntra_managed_call(c,id,1,STR(HOLD),STR(""),500,&job));
    token=take(h,STR(HOLD),STR(""));
    assert(result(c,id,job).grpc_code == 4); /* the deadline won; lease still live */
    do { OK(syntra_listener_cancelled(h,token,&cancelled)); if (!cancelled) tick(); } while (!cancelled);
    int rc = syntra_listener_complete(h,token,0,STR("late"));
    assert(rc == SYNTRA_STALE || rc == SYNTRA_OK);
    assert(syntra_listener_cancelled(h,token,&cancelled) == SYNTRA_STALE);

    OK(syntra_managed_call(c,id,1,STR(HOLD),STR(""),5000,&job));
    token=take(h,STR(HOLD),STR(""));
    /* Repeated rejected candidates do not surrender a stopped handler's lease,
     * even between exclusive close attempts. Only a valid ack may release it. */
    assert(syntra_listener_complete(h,token,17,STR("")) == SYNTRA_INVALID);
    assert(syntra_listener_close(h) == SYNTRA_SHUTDOWN_INCOMPLETE);
    no_dispatch(h,SYNTRA_CLOSED);
    OK(syntra_listener_cancelled(h,token,&cancelled)); assert(cancelled);
    assert(syntra_listener_complete(h,token,13,STR("nonempty")) == SYNTRA_INVALID);
    assert(syntra_listener_close(h) == SYNTRA_SHUTDOWN_INCOMPLETE);
    assert(syntra_listener_complete(h,token,1,STR("")) == SYNTRA_STALE);
    while ((rc = syntra_listener_close(h)) == SYNTRA_SHUTDOWN_INCOMPLETE) tick();
    OK(rc); /* consumed; no subsequent call on h */
    for (size_t i=0; i<sizeof credential; ++i) assert(credential[i] == 0x5a);
    assert(result(c,id,job).grpc_code != 0); client_close(c,id);
    sdk_lifecycle(cfg,client);
    reentrant_close(cfg,client);
}
