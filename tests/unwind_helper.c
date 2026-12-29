#include <stdint.h>
#include <windows.h>

extern int traced_entry(void);
extern int main(void);

__declspec(noinline) int check_unwind(void) {
    CONTEXT context;
    DWORD64 base, frame;
    PVOID handler;
    PRUNTIME_FUNCTION entry;

    RtlCaptureContext(&context);
    entry = RtlLookupFunctionEntry(context.Rip, &base, NULL);
    if (!entry) return 10;
    RtlVirtualUnwind(UNW_FLAG_NHANDLER, base, context.Rip, entry,
                     &context, &handler, &frame, NULL);

    entry = RtlLookupFunctionEntry(context.Rip, &base, NULL);
    if (!entry || base + entry->BeginAddress != (DWORD64)(uintptr_t)&traced_entry) return 11;
    RtlVirtualUnwind(UNW_FLAG_NHANDLER, base, context.Rip, entry,
                     &context, &handler, &frame, NULL);

    entry = RtlLookupFunctionEntry(context.Rip, &base, NULL);
    if (!entry || base + entry->BeginAddress != (DWORD64)(uintptr_t)&main) return 12;
    return 0;
}
