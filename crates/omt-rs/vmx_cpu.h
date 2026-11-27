/* Force-included into libvmx on non-MSVC x86 (see build.rs).
 *
 * libvmx picks its AVX2 path with __builtin_cpu_supports, which reads
 * compiler-rt's __cpu_model. Android's x86_64 toolchain can't link that into
 * position-independent code (the app's shared library), so the builtin is
 * replaced here by the same check done directly with CPUID: AVX2 and BMI2
 * present, and the OS saving the YMM registers (OSXSAVE, XCR0 bits 1-2), as
 * the builtin also requires. */
#ifndef OMT_VMX_CPU_H
#define OMT_VMX_CPU_H

#include <cpuid.h>
#include <string.h>

static inline int omt_vmx_os_saves_ymm(void) {
    unsigned a, b, c, d;
    if (!__get_cpuid(1, &a, &b, &c, &d)) return 0;
    if (!(c & bit_OSXSAVE) || !(c & bit_AVX)) return 0;
    unsigned lo, hi;
    __asm__ volatile("xgetbv" : "=a"(lo), "=d"(hi) : "c"(0));
    (void)hi;
    return (lo & 6) == 6;
}

static inline int omt_vmx_cpu_supports(const char *feature) {
    unsigned a, b, c, d;
    if (!__get_cpuid_count(7, 0, &a, &b, &c, &d)) return 0;
    if (strcmp(feature, "avx2") == 0) return (b & bit_AVX2) && omt_vmx_os_saves_ymm();
    if (strcmp(feature, "bmi2") == 0) return (b & bit_BMI2) != 0;
    return 0;
}

#define __builtin_cpu_supports(feature) omt_vmx_cpu_supports(feature)

#endif
