/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once
#include <stdbool.h>
#include <stddef.h>
#include <string.h>
static bool serein_hex_length(const char *value, size_t minimum, size_t maximum) {
  size_t length = strnlen(value, maximum + 1);
  if (length < minimum || length > maximum || length % 2) return false;
  for (size_t i = 0; i < length; i++) {
    char c = value[i];
    if (!((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F'))) return false;
  }
  return true;
}
