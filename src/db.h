/* Live time-series database: the open raw chunk in memory, an append-only
 * WAL for crash safety, hourly sealing into chunk files, rollups, retention. */
#ifndef VITALS_DB_H
#define VITALS_DB_H

#include "series.h"
#include "store.h"

typedef struct {
    char *root;
    tiers_t tiers;
    registry_t *reg;
    uint32_t interval, slots;
    int64_t open_start;
    int32_t **cols; /* per registry id: open-chunk column or NULL */
    size_t ncols;
    scratch_t scratch;
    int wal_fd;
    buf_t wal_buf;
    size_t wal_defined;
    int64_t *wal_prev;
    size_t wal_prev_cap;
    uint64_t last_sync_ns, sync_every_ns, wal_bytes;
    int64_t last_t;
    uint64_t sealed;
    bool quiet;
} db_t;

void db_init(db_t *db, const char *root, tiers_t tiers, registry_t *reg);
void db_free(db_t *db);
/* Recover the open chunk from the WAL, then start a fresh WAL. */
int db_recover(db_t *db, int64_t now);
/* Append a sample (values indexed by registry id) at unix time t. */
int db_append(db_t *db, int64_t t, const int64_t *vals, size_t n);
int db_seal(db_t *db);
void db_sync(db_t *db);
void db_retention(db_t *db, int64_t now);
int64_t db_value_at(const db_t *db, uint32_t id, int64_t t);
/* Range query over files of the chosen tier plus the open chunk. */
void db_query(db_t *db, const str_t *names, size_t n, int64_t start, int64_t end, uint32_t step, result_t *out);

#endif
