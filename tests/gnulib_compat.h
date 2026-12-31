/* What the C helpers of the vendored GNU suites (genfile.c and others) need
   from the gnulib headers of a GNU build tree, so that
   tests/run_gnu_testsuite.py can build them without one. glibc only. */
#include <argp.h>
#include <ctype.h>
#include <errno.h>
#include <error.h>
#include <inttypes.h>
#include <locale.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

#define _(s) (s)
#define N_(s) s
#define O_BINARY 0
#define PACKAGE "genfile"
#define VERSION "vendored"
#define PACKAGE_BUGREPORT ""
#define LOCALEDIR ""
#define bindtextdomain(p, d) ((void) 0)
#define textdomain(p) ((void) 0)
#define set_program_name(n) (program_name = (n))
#define c_isblank isblank
#define c_isspace isspace
#define EXPR_SIGNED(e) ((__typeof__ (e)) -1 < 0)
#define ST_IS_SPARSE(st) ((st).st_blocks < ((st).st_size + 511) / 512)
#define XARGMATCH(what, arg, args, vals) ((vals)[find_arg (what, arg, args)])
#define gettime(ts) clock_gettime (CLOCK_REALTIME, ts)
#define get_stat_mtime(st) ((st)->st_mtim)

/* Weak, because genfile.c has its own. */
__attribute__ ((weak)) const char *program_name;

static inline void *
need (void *p)
{
  if (!p)
    error (EXIT_FAILURE, errno, "memory exhausted");
  return p;
}
#define xmalloc(n) need (malloc (n))
#define xcalloc(n, s) need (calloc (n, s))

static inline int
find_arg (const char *what, const char *arg, const char *const *args)
{
  for (int i = 0; args[i]; i++)
    if (strcmp (args[i], arg) == 0)
      return i;
  error (EXIT_FAILURE, 0, "invalid argument '%s' for '%s'", arg, what);
  return 0;
}

static inline struct timespec
timespec_sub (struct timespec a, struct timespec b)
{
  struct timespec r = { a.tv_sec - b.tv_sec, a.tv_nsec - b.tv_nsec };
  if (r.tv_nsec < 0)
    {
      r.tv_sec--;
      r.tv_nsec += 1000000000;
    }
  return r;
}

/* date(1) is built on the same gnulib parser. */
static inline bool
parse_datetime (struct timespec *ts, const char *text, const void *now)
{
  long long sec;
  FILE *p;
  int n;
  (void) now;
  setenv ("GENFILE_DATE", text, 1);
  p = popen ("date -d \"$GENFILE_DATE\" '+%s %N'", "r");
  if (!p)
    return false;
  n = fscanf (p, "%lld %ld", &sec, &ts->tv_nsec);
  ts->tv_sec = sec;
  return pclose (p) == 0 && n == 2;
}
