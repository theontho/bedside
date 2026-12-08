// Process trees of agent-coord leases (macOS job tracking; port of the Tree in
// jobs.zig via the C port). The walk itself is portable so the tests run
// everywhere.
#include <stdlib.h>
#include <string.h>

#import "VTJobs.h"
#import "VTCUtil.h"

static uint64_t addu(uint64_t a, uint64_t b) { return a + b < a ? UINT64_MAX : a + b; }
static uint64_t subs0(uint64_t a, uint64_t b) { return a > b ? a - b : 0; }

static int entry_cmp(const void *a, const void *b) {
    const VTProcEntry *x = a, *y = b;
    if (x->ppid != y->ppid) return x->ppid < y->ppid ? -1 : 1;
    return x->pid < y->pid ? -1 : x->pid > y->pid;
}

void vt_proc_entries_sort(VTProcEntry *p, size_t n) {
    if (n > 1) qsort(p, n, sizeof *p, entry_cmp);
}

static int member_cmp(const void *a, const void *b) {
    const VTTreeMember *x = a, *y = b;
    return x->pid < y->pid ? -1 : x->pid > y->pid;
}

/* The member with pid in list (sorted by pid). */
static VTTreeMember *by_pid(VTTreeMember *list, size_t n, int32_t pid) {
    size_t lo = 0, hi = n;
    while (lo < hi) {
        size_t mid = (lo + hi) / 2;
        if (list[mid].pid < pid) lo = mid + 1;
        else hi = mid;
    }
    return lo < n && list[lo].pid == pid ? &list[lo] : NULL;
}

static VTTreeMember *find_in(VTTreeMember *list, size_t n, int32_t pid, uint64_t start_us) {
    VTTreeMember *m = by_pid(list, n, pid);
    return m && m->start_us == start_us ? m : NULL;
}

static void push_next(VTProcTree *t, const VTProcEntry *e) {
    if (t->nnext == t->cap_next) {
        t->cap_next = t->cap_next ? t->cap_next * 2 : 16;
        t->next = xrealloc(t->next, t->cap_next * sizeof *t->next);
    }
    VTTreeMember *m = &t->next[t->nnext++];
    memset(m, 0, sizeof *m);
    m->pid = e->pid;
    m->ppid = e->ppid;
    m->start_us = e->start_us;
}

bool vt_proc_tree_sample(VTProcTree *t, const VTProcEntry *procs, size_t n, int32_t root, uint64_t root_start_us,
                      VTProcReaderFn read, void *ctx) {
    const VTProcEntry *re = NULL;
    for (size_t i = 0; i < n; i++)
        if (procs[i].pid == root) {
            re = &procs[i];
            break;
        }
    if (!re || re->start_us != root_start_us) return false;
    t->nnext = 0;
    push_next(t, re);
    /* breadth of the walk: members are appended in visit order */
    for (size_t k = 0; k < t->nnext; k++) {
        int32_t pid = t->next[k].pid;
        /* children: the run of entries whose ppid is pid */
        size_t lo = 0, hi = n;
        while (lo < hi) {
            size_t mid = (lo + hi) / 2;
            if (procs[mid].ppid < pid) lo = mid + 1;
            else hi = mid;
        }
        for (size_t i = lo; i < n && procs[i].ppid == pid; i++) {
            if (procs[i].pid == pid || procs[i].pid <= 0) continue;
            if (t->nnext >= VT_TREE_MAX_MEMBERS) break;
            push_next(t, &procs[i]);
        }
    }
    if (t->nnext > 1) qsort(t->next, t->nnext, sizeof *t->next, member_cmp);
    for (size_t i = 0; i < t->nnext; i++) {
        VTTreeMember *m = &t->next[i];
        VTProcUsage u;
        if (read(ctx, m->pid, &u)) {
            m->use = u;
            m->read_ok = true;
        } else {
            /* unreadable now: keep the last counters */
            VTTreeMember *o = find_in(t->members, t->nmembers, m->pid, m->start_us);
            if (o) {
                m->use = o->use;
                m->use.mem = 0;
            }
        }
    }
    /* members that vanished: their counted CPU goes to the parent's credit */
    for (size_t i = 0; i < t->nmembers; i++) {
        const VTTreeMember *o = &t->members[i];
        if (find_in(t->next, t->nnext, o->pid, o->start_us)) continue;
        VTTreeMember *p = by_pid(t->next, t->nnext, o->ppid);
        if (p) {
            p->cred_u = addu(p->cred_u, addu(addu(o->use.u, o->use.cu), o->cred_u));
            p->cred_s = addu(p->cred_s, addu(addu(o->use.s, o->use.cs), o->cred_s));
        }
    }
    uint64_t mem = 0;
    bool has_e = false;
    for (size_t i = 0; i < t->nnext; i++) {
        VTTreeMember *m = &t->next[i];
        VTTreeMember zero = {0};
        const VTTreeMember *o = find_in(t->members, t->nmembers, m->pid, m->start_us);
        if (!o) o = &zero;
        uint64_t dcu = subs0(m->use.cu, o->use.cu), cred = addu(o->cred_u, m->cred_u);
        uint64_t take = dcu < cred ? dcu : cred;
        dcu -= take;
        m->cred_u = cred - take;
        t->u = addu(t->u, addu(subs0(m->use.u, o->use.u), dcu));
        uint64_t dcs = subs0(m->use.cs, o->use.cs);
        cred = addu(o->cred_s, m->cred_s);
        take = dcs < cred ? dcs : cred;
        dcs -= take;
        m->cred_s = cred - take;
        t->s = addu(t->s, addu(subs0(m->use.s, o->use.s), dcs));
        t->rd = addu(t->rd, subs0(m->use.rd, o->use.rd));
        t->wr = addu(t->wr, subs0(m->use.wr, o->use.wr));
        t->e = addu(t->e, subs0(m->use.e, o->use.e));
        if (m->read_ok) mem = addu(mem, m->use.mem);
        has_e = has_e || m->use.has_e;
    }
    t->mem = mem;
    t->has_e = has_e;
    /* swap the lists */
    VTTreeMember *tm = t->members;
    size_t tc = t->cap_members;
    t->members = t->next;
    t->nmembers = t->nnext;
    t->cap_members = t->cap_next;
    t->next = tm;
    t->cap_next = tc;
    t->nnext = 0;
    return true;
}

void vt_proc_tree_free(VTProcTree *t) {
    free(t->members);
    free(t->next);
    memset(t, 0, sizeof *t);
}
