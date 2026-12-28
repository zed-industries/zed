#include "status_led.h"
#include <stdio.h>

int main(void) {
    if (!status_led_is_on(0) || !status_led_is_on(249) ||
        status_led_is_on(250) || status_led_is_on(999) ||
        !status_led_is_on(1000)) {
        fputs("Status LED timing check failed\n", stderr);
        return 1;
    }
    puts("Status LED timing checks passed");
    return 0;
}
