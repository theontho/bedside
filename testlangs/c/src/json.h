/* Minimal JSON reader (agent-coord state, the jobs API) and string escaper. */
#ifndef VITALS_JSON_H
#define VITALS_JSON_H

#include "util.h"

typedef enum { J_NULL, J_BOOL, J_NUM, J_STR, J_ARR, J_OBJ } jtype_t;

typedef struct jval {
    jtype_t type;
    double num;
    bool b;
    char *str;           /* J_STR: decoded, NUL-terminated */
    size_t n;            /* J_ARR / J_OBJ: element count */
    char **keys;         /* J_OBJ */
    struct jval *items;  /* J_ARR / J_OBJ */
} jval_t;

/* Parse text (len bytes); returns 0 and fills *out, or -1. Depth-limited. */
int json_parse(const char *text, size_t len, jval_t *out);
void json_free(jval_t *v);
const jval_t *json_get(const jval_t *obj, const char *key);
const char *json_str(const jval_t *v);   /* "" unless a string */
double json_num(const jval_t *v);        /* 0 unless a number */
void json_escape(buf_t *b, const char *s, size_t n);

#endif
