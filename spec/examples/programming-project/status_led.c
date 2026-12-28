#include "status_led.h"

bool status_led_is_on(uint32_t elapsed_ms) {
    return elapsed_ms % 1000 < 250;
}
