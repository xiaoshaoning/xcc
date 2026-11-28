// The SDK's own surface, used rather than merely included: open a file, write it, read it back,
// ask how long it is, and ask why a missing one is missing.
//
// Three things make this a measurement and not a demonstration. The file is opened **binary** -
// `CreateFileA` and `WriteFile` translate nothing, so the bytes are the bytes - the numbers are the
// platform's answers rather than this compiler's (`GetFileSizeEx` fills a `LARGE_INTEGER`, and
// `GetLastError` after a missing file is `ERROR_FILE_NOT_FOUND`), and the output is written with
// `WriteFile` on the standard handle rather than `printf`, so what is being tested is the import
// path and not the C library on top of it.
//
// Nothing here is timed, nothing depends on the machine's locale or on which directory it runs in,
// and the file it makes is removed before it returns. A `clang` build of this same source prints the
// same bytes; that is where `expected` came from.
#include <windows.h>

// The number, in decimal, without a formatter: `<stdio.h>` would be a second runtime in the same
// test, and this way a wrong `DWORD` cannot hide behind `%lu`.
static void number(unsigned long value) {
    char digits[24];
    int at = 23;
    digits[at] = 0;
    if (value == 0) {
        digits[--at] = '0';
    }
    while (value > 0) {
        digits[--at] = (char)('0' + (int)(value % 10));
        value /= 10;
    }
    DWORD written = 0;
    WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), &digits[at], (DWORD)(23 - at), &written, NULL);
}

static void text(const char *words) {
    DWORD length = 0;
    while (words[length] != 0) {
        length++;
    }
    DWORD written = 0;
    WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), words, length, &written, NULL);
}

int main(void) {
    const char *path = "xcc-win32-fixture.bin";
    const char payload[] = "hello, win32";
    const DWORD payload_length = (DWORD)(sizeof payload - 1);

    HANDLE file = CreateFileA(path, GENERIC_WRITE, 0, NULL, CREATE_ALWAYS,
                              FILE_ATTRIBUTE_NORMAL, NULL);
    if (file == INVALID_HANDLE_VALUE) {
        text("create failed\n");
        return 1;
    }
    DWORD written = 0;
    BOOL wrote = WriteFile(file, payload, payload_length, &written, NULL);
    text("written ");
    number(wrote ? written : 0);
    text("\n");
    CloseHandle(file);

    file = CreateFileA(path, GENERIC_READ, 0, NULL, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, NULL);
    if (file == INVALID_HANDLE_VALUE) {
        text("open failed\n");
        return 1;
    }
    LARGE_INTEGER size;
    size.QuadPart = 0;
    BOOL sized = GetFileSizeEx(file, &size);
    text("size ");
    number(sized ? (unsigned long)size.QuadPart : 0);
    text("\n");

    char buffer[64];
    DWORD read = 0;
    BOOL got = ReadFile(file, buffer, (DWORD)sizeof buffer - 1, &read, NULL);
    buffer[got ? read : 0] = 0;
    text("data ");
    text(got ? buffer : "read failed");
    text("\n");
    CloseHandle(file);

    file = CreateFileA("xcc-no-such-file-anywhere", GENERIC_READ, 0, NULL, OPEN_EXISTING,
                       FILE_ATTRIBUTE_NORMAL, NULL);
    text("missing ");
    number(file == INVALID_HANDLE_VALUE ? GetLastError() : 0);
    text("\n");

    DeleteFileA(path);
    text("done\n");
    return 0;
}
