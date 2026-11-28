/* vcruntime.h - the little of the MSVC toolset's header that the Windows SDK's headers need.
 *
 * This is a **fallback**, not a bridge: it is read only when neither this compiler's own headers nor
 * the host's include directories have `vcruntime.h`, so a machine with Visual Studio installed gets
 * Microsoft's file, with everything in it, and nothing here is ever shadowed.
 *
 * Why it exists: the SDK's `corecrt.h` opens with `#include <vcruntime.h>`, and that header belongs
 * to the *toolset* rather than to the SDK. A machine with the Windows SDK and no Visual Studio can
 * therefore find `windows.h` and not compile it - which is exactly what CI found, with the SDK
 * fixtures reporting "unknown `#pragma region`" and then failing on the missing header.
 *
 * The content is the minimum those headers use: the calling-convention and `__declspec` spellings
 * they expect to exist, and the two types `corecrt.h` needs before it can define anything. It
 * declares nothing the UCRT does not export, and it is deliberately small: the more it declared, the
 * more it could get wrong that Microsoft's own would have got right.
 */
#ifndef _VCRUNTIME_H
#define _VCRUNTIME_H

#include <vadefs.h>
/* Microsoft's own `vcruntime.h` includes this, and the SDK's headers depend on it: `corecrt.h`
 * writes `_Field_range_(1, 2) int _locale_mb_cur_max;` and every SAL name is defined by `sal.h` and
 * by nothing else. Without this line `windows.h` reports "expected a member type" at that member,
 * with the annotation mistaken for a type. */
#include <sal.h>

/* `corecrt.h` guards its declarations with this pair, which is how the toolset's header tells a C
 * compiler from a C++ one. */
#ifdef __cplusplus
#define _CRT_BEGIN_C_HEADER extern "C" {
#define _CRT_END_C_HEADER }
#else
#define _CRT_BEGIN_C_HEADER
#define _CRT_END_C_HEADER
#endif

/* The calling-convention spelling the SDK's own prototypes use: `<ucrt/corecrt_startup.h>` writes
 * `int __CRTDECL _initialize_narrow_environment(void);` and the toolset is where `__CRTDECL` comes
 * from. It is `__cdecl` on this target and the words mean the same thing to this compiler, which is
 * why the definition is a rename and not a feature. Found the way the rest of this file was found:
 * by compiling `<process.h>` against the Kits alone and reading what the diagnostic named. */
#ifndef __CRTDECL
#define __CRTDECL __cdecl
#endif

/* `corecrt.h` builds `_CRT_OBSOLETE(x)` out of this, so a program that uses a name Microsoft retired -
 * `_getpid` is one, at `<process.h>`'s own line - needs the spelling to exist. No header in the SDK
 * defines it; the toolset's `vcruntime.h` does. `__declspec(deprecated(...))` is read and dropped like
 * every other `__declspec`, which is the honest treatment: this compiler has no deprecation notices
 * to print. */
#ifndef _CRT_DEPRECATE_TEXT
#define _CRT_DEPRECATE_TEXT(_Text) __declspec(deprecated(_Text))
#endif

/* And the same for the one the SDK *uses* 135 times and defines nowhere: `corecrt.h` writes
 * `_CRT_INSECURE_DEPRECATE(_wsopen_s)` in front of every prototype whose name ends in `_s`, and the
 * definition is the toolset's. Without it, `<process.h>` reports "expected a type specifier" at each
 * of them - 135 times, in one file, which is how a missing macro announces itself. */
#ifndef _CRT_INSECURE_DEPRECATE
#define _CRT_INSECURE_DEPRECATE(_Replacement)                                           _CRT_DEPRECATE_TEXT("This function or variable may be unsafe. Consider using "                          #_Replacement " instead. See online help for details.")
#endif

/* The types `corecrt.h` uses before it defines anything of its own. */
#ifndef _SIZE_T_DEFINED
#define _SIZE_T_DEFINED
typedef unsigned __int64 size_t;
#endif
#ifndef _WCHAR_T_DEFINED
#define _WCHAR_T_DEFINED
typedef unsigned short wchar_t;
#endif

/* The pointer-sized integers. Microsoft's header establishes these too, and the SDK's `corecrt.h`
 * uses `uintptr_t` in a prototype eight lines after including this file - so a compiler that reaches
 * `_invoke_watson` without them reports "expected `)` after the parameters" at the argument that has
 * the type. The guards are MSVC's own, so a host that has already defined them keeps its own. */
#ifndef _INTPTR_T_DEFINED
#define _INTPTR_T_DEFINED
typedef __int64 intptr_t;
#endif
#ifndef _UINTPTR_T_DEFINED
#define _UINTPTR_T_DEFINED
typedef unsigned __int64 uintptr_t;
#endif
#ifndef _PTRDIFF_T_DEFINED
#define _PTRDIFF_T_DEFINED
typedef __int64 ptrdiff_t;
#endif

/* The alignment the SDK's headers lay their structures out with. Microsoft's `vcruntime.h` defines
 * it - `safeint.h` and the exception records write `#pragma pack(push, _CRT_PACKING)` - and it is
 * not in the Windows SDK, which is why a machine with the SDK and no toolset could not compile
 * `excpt.h`. Eight is the value MSVC gives it: the packing of every structure the SDK declares. */
#define _CRT_PACKING 8

/* A null pointer constant and the two `__pragma` spellings the SDK's headers write. `__pragma` is
 * MSVC's, and this compiler reads `#pragma` at line scope only - `__pragma` inside a macro is
 * dropped, which is what an attribute-style pragma is for. */
#ifndef NULL
#define NULL ((void *)0)
#endif
#define __pragma(...) __xcc_pragma(__VA_ARGS__)

#endif
