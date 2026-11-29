/* vadefs.h - what mingw-w64's headers ask about varargs, answered in this compiler's terms.
 *
 * Not a C99 header and not part of this compiler's runtime: a *bridge*. A system SDK has to know how
 * the compiler spells `va_list` before it can declare a variadic function, and mingw-w64's
 * `vadefs.h` decides by asking whether it is GCC, `clang`, or MSVC - and says `#error VARARGS not
 * implemented for this compiler` about anything else. The honest answer is neither of those three,
 * so this header answers the question the SDK is really asking: `va_list` is a `char *` on this
 * target (the Win64 ABI's own definition, which is also what MSVC spells), and the four
 * `_crt_va_*` names are this compiler's `stdarg.h` macros under the SDK's spelling.
 *
 * It shadows the SDK's own `vadefs.h`, which is why this file's include guard is that file's.
 */
#ifndef _INC_VADEFS
#define _INC_VADEFS

#include <stdarg.h>

/* **The packing number belongs here, not in `vcruntime.h`.** It is defined by the *toolset's*
 * `vadefs.h` (line 14 of MSVC 14.44's copy), and that file is one this bridge shadows - so a machine
 * with Microsoft's `vcruntime.h` asked this header for `_CRT_PACKING`, got nothing, and every
 * `#pragma pack(push, _CRT_PACKING)` in `excpt.h` and `safeint.h` expanded to a pragma with no
 * argument. Found the moment the toolset search learned to look in `Program Files (x86)`: the
 * *fallback* `vcruntime.h` defines it too, which is why nothing showed it while the toolset was
 * invisible. */
#ifndef _CRT_PACKING
#define _CRT_PACKING 8
#endif

/* **`uintptr_t` and `intptr_t` are *this file's* in Microsoft's toolset**, and this bridge shadows
 * that file - so a machine using the toolset got `void __cdecl __security_check_ai_cookie(_In_
 * uintptr_t _StackCookie);` with `uintptr_t` unknown, the parameter read as a name of type `int`,
 * and five errors inside `vcruntime.h`. The same lesson as `_CRT_PACKING` above, in the same file,
 * found the same way: whatever the shadowed file declares, the shadow must declare.
 *
 * Gated on `_WIN64` exactly as the toolset's copy is, because that is the difference between the two
 * widths and this compiler never follows the other branch. */
#ifndef _UINTPTR_T_DEFINED
#define _UINTPTR_T_DEFINED
#ifdef _WIN64
typedef unsigned __int64 uintptr_t;
typedef __int64 intptr_t;
#else
typedef unsigned int uintptr_t;
typedef int intptr_t;
#endif
#endif

/* `stdarg.h` above has defined `va_list` and the four macros. The SDK's names for them: */
#ifndef _VA_LIST_DEFINED
#define _VA_LIST_DEFINED
#endif

#define _crt_va_start(list, last) va_start(list, last)
#define _crt_va_arg(list, type) va_arg(list, type)
#define _crt_va_end(list) va_end(list)
#define _crt_va_copy(into, from) ((into) = (from))

/* `_ADDRESSOF(v)` is `&(v)`, and `__gnuc_va_list` is only ever named under `__GNUC__` - which this
 * compiler does not define, because it is not GCC and would then be offered `__builtin_va_list`,
 * statement expressions and the rest. */
#define _ADDRESSOF(v) (&(v))

#endif
