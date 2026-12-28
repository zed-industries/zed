.PHONY: test clean

test: .build/status_led_test
	./.build/status_led_test

.build/status_led_test: status_led.c status_led_test.c status_led.h
	mkdir -p .build
	$(CC) $(CPPFLAGS) $(CFLAGS) -std=c17 -Wall -Wextra -pedantic status_led.c status_led_test.c $(LDFLAGS) -o $@

clean:
	rm -f .build/status_led_test
