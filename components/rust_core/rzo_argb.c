/* Native ESP-IDF RMT signaling for the original Nexus fan LEDs.
 * Rust owns configuration and rendering. Only its single LED task calls here.
 * AP4 reference: 10 MHz, WS2812-style GRB timing; physical verification pending.
 */
#include <stdint.h>
#include <stdbool.h>
#include <stddef.h>
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "driver/rmt_tx.h"
#include "esp_err.h"

#define LED_COUNT_MAX 12
static rmt_channel_handle_t channel;
static rmt_encoder_handle_t encoder;
/* Static storage also survives an uncertain DMA/interrupt completion. */
static rmt_symbol_word_t frame[LED_COUNT_MAX * 24 + 1];

int rzo_argb_init(int gpio) {
    const rmt_tx_channel_config_t cfg = {
        .gpio_num = gpio,
        .clk_src = RMT_CLK_SRC_DEFAULT,
        .resolution_hz = 10000000,
        .mem_block_symbols = 64,
        .trans_queue_depth = 1,
    };
    const rmt_copy_encoder_config_t ec = {};
    esp_err_t e = rmt_new_tx_channel(&cfg, &channel);
    if (e != ESP_OK) return e;
    e = rmt_new_copy_encoder(&ec, &encoder);
    if (e != ESP_OK) { rmt_del_channel(channel); channel = NULL; return e; }
    e = rmt_enable(channel);
    if (e != ESP_OK) {
        rmt_del_encoder(encoder); rmt_del_channel(channel);
        encoder = NULL; channel = NULL;
    }
    return e;
}

int rzo_argb_send(const uint8_t *rgb) {
    unsigned pos = 0;
    for (unsigned i = 0; i < LED_COUNT_MAX; ++i) {
        const uint8_t grb[3] = {rgb[i*3+1], rgb[i*3], rgb[i*3+2]};
        for (unsigned c = 0; c < 3; ++c) {
            for (int bit = 7; bit >= 0; --bit) {
                const bool one = (grb[c] >> bit) & 1;
                frame[pos++] = (rmt_symbol_word_t){
                    .level0 = 1, .duration0 = one ? 9 : 3,
                    .level1 = 0, .duration1 = one ? 3 : 9,
                };
            }
        }
    }
    frame[pos] = (rmt_symbol_word_t){.level0=0,.duration0=400,.level1=0,.duration1=400};
    const rmt_transmit_config_t tc = {.loop_count = 0};
    esp_err_t e = rmt_transmit(channel, encoder, frame, sizeof(frame), &tc);
    if (e != ESP_OK) return e;
    /* On timeout the caller ends only the LED task; never reuses the buffer. */
    return rmt_tx_wait_all_done(channel, 100);
}

void rzo_argb_end_task(void) { vTaskDelete(NULL); }
