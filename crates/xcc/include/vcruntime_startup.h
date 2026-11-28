// What the toolset's `vcruntime_startup.h` declares, for a machine that has the Kits and no toolset.
//
// `<ucrt/corecrt_startup.h>` includes it from `<process.h>` and then uses `_crt_argv_mode`, which
// **only** this header defines - so a copy that says nothing does not compile, and saying so is the
// first thing the compiler did when it was asked. Everything else `corecrt_startup.h` needs it
// defines itself: `_PVFV`, `_PIFV`, `_onexit_t`, `_onexit_table_t` and the `_initialize_onexit_table`
// / `_register_onexit_function` / `_execute_onexit_table` / `_crt_atexit` family. The toolset's copy
// also declares the `__vcrt_*` startup hooks, which the CRT's own object files link against and no C
// source can name; those are left out deliberately, and a program that reaches for one gets a
// diagnostic with its name in it rather than a link error with a guess.
//
// The values are the ones the UCRT's `_configure_narrow_argv` documents: "no arguments", "the
// command line as one string", "the command line split". They are positional, in this order, which
// is why the order is the comment.
#ifndef _VCSTARTUP_INCLUDED
#define _VCSTARTUP_INCLUDED

#include <vcruntime.h>

typedef enum _crt_argv_mode {
    _crt_argv_no_arguments,
    _crt_argv_unexpanded_arguments,
    _crt_argv_expanded_arguments
} _crt_argv_mode;

#endif // _VCSTARTUP_INCLUDED
