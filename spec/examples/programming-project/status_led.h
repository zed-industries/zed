#ifndef STATUS_LED_H
#define STATUS_LED_H

#include <stdbool.h>
#include <stdint.h>

// Compute the indicator output from milliseconds since controller startup.
bool status_led_is_on(uint32_t elapsed_ms);

#endif
