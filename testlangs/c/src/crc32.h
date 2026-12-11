#pragma once
/* CRC-32 (IEEE 802.3, reflected 0xEDB88320), slicing-by-8. Shared with
 * vitals-objc, which compiles crc32.c through objc/src/VTCrc32.m. */
#include <stddef.h>
#include <stdint.h>

uint32_t crc32_s8(const void *data, size_t n);
