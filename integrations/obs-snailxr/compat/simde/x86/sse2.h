/* Minimal stand-in for SIMD Everywhere, used by build.sh only when the real
 * simde headers are missing. libobs' util/sse-intrin.h includes
 * <simde/x86/sse2.h> with native aliases; on x86/x86_64 those are the
 * compiler's own SSE2 intrinsics. Install simde for other architectures. */
#pragma once
#if defined(__x86_64__) || (defined(__i386__) && defined(__SSE2__))
#include <emmintrin.h>
#else
#error "install the simde headers (simde package) to build on this architecture"
#endif
