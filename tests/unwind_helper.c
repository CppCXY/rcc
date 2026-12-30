/*
 * Walk two generated frames with the Windows x64 unwinder.
 *
 * This deliberately avoids <windows.h>: the helper is compiled by rcc itself,
 * so it declares only the small part of the Win64 ABI it needs. The CONTEXT
 * layout is fixed by that ABI; on x64 its size is 1232 bytes and Rip is at
 * offset 248. RtlCaptureContext requires 16-byte alignment, which the caller
 * provides by aligning a byte buffer.
 */

typedef unsigned char u8;
typedef unsigned int u32;
typedef unsigned long long u64;

typedef struct RuntimeFunction {
    u32 begin;
    u32 end;
    u32 unwind_info;
} RuntimeFunction;

void RtlCaptureContext(void *context);
RuntimeFunction *RtlLookupFunctionEntry(u64 control_pc, u64 *image_base, void *history);
void *RtlVirtualUnwind(u32 handler_type, u64 image_base, u64 control_pc,
                       RuntimeFunction *function_entry, void *context,
                       void **handler_data, u64 *establisher_frame,
                       void *context_pointers);

extern int traced_entry(void);
extern int main(void);

static u64 context_rip(void *context)
{
    return *(u64 *)((u8 *)context + 248);
}

__declspec(noinline) int check_unwind(void)
{
    u8 storage[1232 + 16];
    u64 address = (u64)storage;
    void *context = (void *)((address + 15ULL) & ~15ULL);
    u64 base;
    u64 frame = 0;
    void *handler = 0;
    RuntimeFunction *entry;

    RtlCaptureContext(context);
    entry = RtlLookupFunctionEntry(context_rip(context), &base, 0);
    if (!entry) return 10;
    RtlVirtualUnwind(0, base, context_rip(context), entry, context, &handler, &frame, 0);

    entry = RtlLookupFunctionEntry(context_rip(context), &base, 0);
    if (!entry || base + entry->begin != (u64)&traced_entry) return 11;
    RtlVirtualUnwind(0, base, context_rip(context), entry, context, &handler, &frame, 0);

    entry = RtlLookupFunctionEntry(context_rip(context), &base, 0);
    if (!entry || base + entry->begin != (u64)&main) return 12;
    return 0;
}
