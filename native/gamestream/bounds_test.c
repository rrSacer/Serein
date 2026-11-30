/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "bounds.h"
#ifdef NDEBUG
#undef NDEBUG
#endif
#include <assert.h>
int main(void) {
  char response[130]; memset(response, 'a', sizeof(response));
  response[129] = 0;
  /* Regression: floor(length/2) admitted 129 digits into a 64-byte stack buffer. */
  assert(!serein_hex_length(response, 96, 96));
  response[96] = 0; assert(serein_hex_length(response, 96, 96));
  response[95] = 0; assert(!serein_hex_length(response, 96, 96));
  response[95] = 'z'; assert(!serein_hex_length(response, 96, 96));
  assert(!serein_hex_length("00g0", 4, 4));
  return 0;
}
