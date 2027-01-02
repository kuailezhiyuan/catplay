// SPDX-License-Identifier: GPL-2.0-only
#define _POSIX_C_SOURCE 200809L

#include <alloca.h>
#include <alsa/asoundlib.h>
#include <errno.h>
#include <libusb-1.0/libusb.h>
#include <math.h>
#include <signal.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

static const double PI = 3.14159265358979323846;
static volatile sig_atomic_t g_stop = 0;

static void on_signal(int sig)
{
    (void)sig;
    g_stop = 1;
}

static void print_usb_string(libusb_device_handle *handle, uint8_t index, const char *label)
{
    unsigned char buf[256];

    if (!index || !handle)
        return;
    int ret = libusb_get_string_descriptor_ascii(handle, index, buf, sizeof(buf) - 1);
    if (ret > 0) {
        buf[ret] = '\0';
        printf("  %s: %s\n", label, (const char *)buf);
    }
}

static int cmd_lsusb(void)
{
    libusb_context *ctx = NULL;
    libusb_device **list = NULL;
    int ret = libusb_init(&ctx);
    if (ret < 0) {
        fprintf(stderr, "p2l-usb-probe: libusb_init failed: %s\n", libusb_error_name(ret));
        return 1;
    }

    ssize_t count = libusb_get_device_list(ctx, &list);
    if (count < 0) {
        fprintf(stderr, "p2l-usb-probe: libusb_get_device_list failed: %s\n", libusb_error_name((int)count));
        libusb_exit(ctx);
        return 1;
    }

    if (count == 0)
        puts("No USB devices found.");

    for (ssize_t i = 0; i < count; i++) {
        libusb_device *dev = list[i];
        struct libusb_device_descriptor desc;
        ret = libusb_get_device_descriptor(dev, &desc);
        if (ret < 0) {
            printf("  Device descriptor unavailable: %s\n", libusb_error_name(ret));
            continue;
        }

        printf("Bus %03u Device %03u: ID %04x:%04x bcdUSB=%x.%02x class=0x%02x sub=0x%02x proto=0x%02x configs=%u\n",
               libusb_get_bus_number(dev),
               libusb_get_device_address(dev),
               desc.idVendor,
               desc.idProduct,
               (desc.bcdUSB >> 8) & 0xff,
               desc.bcdUSB & 0xff,
               desc.bDeviceClass,
               desc.bDeviceSubClass,
               desc.bDeviceProtocol,
               desc.bNumConfigurations);

        libusb_device_handle *handle = NULL;
        int open_ret = libusb_open(dev, &handle);
        if (open_ret == 0) {
            print_usb_string(handle, desc.iManufacturer, "Manufacturer");
            print_usb_string(handle, desc.iProduct, "Product");
            print_usb_string(handle, desc.iSerialNumber, "Serial");
        } else {
            printf("  (open failed: %s; string descriptors unavailable)\n", libusb_error_name(open_ret));
        }

        for (uint8_t c = 0; c < desc.bNumConfigurations; c++) {
            struct libusb_config_descriptor *cfg = NULL;
            int cfg_ret = libusb_get_config_descriptor(dev, c, &cfg);
            if (cfg_ret < 0) {
                printf("  Config[%u]: error %s\n", c, libusb_error_name(cfg_ret));
                continue;
            }
            printf("  Config value=%u attr=0x%02x MaxPower=%umA interfaces=%u\n",
                   cfg->bConfigurationValue,
                   cfg->bmAttributes,
                   (unsigned)cfg->MaxPower * 2u,
                   cfg->bNumInterfaces);
            for (uint8_t j = 0; j < cfg->bNumInterfaces; j++) {
                const struct libusb_interface *intf = &cfg->interface[j];
                for (int a = 0; a < intf->num_altsetting; a++) {
                    const struct libusb_interface_descriptor *alt = &intf->altsetting[a];
                    printf("    IF %u alt %u: class=0x%02x sub=0x%02x proto=0x%02x eps=%u",
                           alt->bInterfaceNumber,
                           alt->bAlternateSetting,
                           alt->bInterfaceClass,
                           alt->bInterfaceSubClass,
                           alt->bInterfaceProtocol,
                           alt->bNumEndpoints);
                    if (handle && alt->iInterface) {
                        unsigned char ibuf[256];
                        int sret = libusb_get_string_descriptor_ascii(handle, alt->iInterface, ibuf, sizeof(ibuf) - 1);
                        if (sret > 0) {
                            ibuf[sret] = '\0';
                            printf(" str=\"%s\"", (const char *)ibuf);
                        }
                    }
                    putchar('\n');
                    for (uint8_t e = 0; e < alt->bNumEndpoints; e++) {
                        const struct libusb_endpoint_descriptor *ep = &alt->endpoint[e];
                        printf("      EP 0x%02x attr=0x%02x maxpkt=%u interval=%u\n",
                               ep->bEndpointAddress,
                               ep->bmAttributes,
                               ep->wMaxPacketSize,
                               ep->bInterval);
                    }
                }
            }
            libusb_free_config_descriptor(cfg);
        }

        if (handle)
            libusb_close(handle);
    }

    libusb_free_device_list(list, 1);
    libusb_exit(ctx);
    return 0;
}

static void probe_pcm_caps(const char *devname)
{
    snd_pcm_t *pcm = NULL;
    int ret = snd_pcm_open(&pcm, devname, SND_PCM_STREAM_PLAYBACK, SND_PCM_NONBLOCK);
    if (ret < 0) {
        printf("      (open playback failed: %s)\n", snd_strerror(ret));
        return;
    }

    snd_pcm_hw_params_t *params = NULL;
    snd_pcm_hw_params_alloca(&params);
    if (snd_pcm_hw_params_any(pcm, params) < 0) {
        printf("      (hw_params_any failed)\n");
        snd_pcm_close(pcm);
        return;
    }

    unsigned int rmin = 0, rmax = 0, cmin = 0, cmax = 0;
    int dir = 0;
    if (snd_pcm_hw_params_get_rate_min(params, &rmin, &dir) == 0 &&
        snd_pcm_hw_params_get_rate_max(params, &rmax, &dir) == 0)
        printf("      rates: %u..%u Hz\n", rmin, rmax);
    if (snd_pcm_hw_params_get_channels_min(params, &cmin) == 0 &&
        snd_pcm_hw_params_get_channels_max(params, &cmax) == 0)
        printf("      channels: %u..%u\n", cmin, cmax);

    static const snd_pcm_format_t fmts[] = {
        SND_PCM_FORMAT_S16_LE,
        SND_PCM_FORMAT_S24_3LE,
        SND_PCM_FORMAT_S24_LE,
        SND_PCM_FORMAT_S32_LE,
        SND_PCM_FORMAT_FLOAT_LE,
    };
    printf("      formats:");
    bool any = false;
    for (size_t i = 0; i < sizeof(fmts) / sizeof(fmts[0]); i++) {
        if (snd_pcm_hw_params_test_format(pcm, params, fmts[i]) == 0) {
            printf(" %s", snd_pcm_format_name(fmts[i]));
            any = true;
        }
    }
    if (!any)
        printf(" (none of common formats)");
    putchar('\n');

    snd_pcm_close(pcm);
}

static bool find_first_playback_pcm(char *out, size_t cap)
{
    int card = -1;
    while (snd_card_next(&card) == 0 && card >= 0) {
        char ctlname[32];
        snd_ctl_t *ctl = NULL;
        snprintf(ctlname, sizeof(ctlname), "hw:%d", card);
        int ret = snd_ctl_open(&ctl, ctlname, 0);
        if (ret < 0) {
            printf("  Cannot open %s: %s\n", ctlname, snd_strerror(ret));
            continue;
        }
        int dev = -1;
        while (snd_ctl_pcm_next_device(ctl, &dev) == 0 && dev >= 0) {
            snd_pcm_info_t *pcminfo = NULL;
            snd_pcm_info_alloca(&pcminfo);
            snd_pcm_info_set_device(pcminfo, (unsigned)dev);
            snd_pcm_info_set_subdevice(pcminfo, 0);
            snd_pcm_info_set_stream(pcminfo, SND_PCM_STREAM_PLAYBACK);
            if (snd_ctl_pcm_info(ctl, pcminfo) == 0) {
                snprintf(out, cap, "hw:%d,%d", card, dev);
                snd_ctl_close(ctl);
                return true;
            }
        }
        snd_ctl_close(ctl);
    }
    return false;
}

static int cmd_audio_list(void)
{
    puts("=== /proc/asound/cards ===");
    FILE *fp = fopen("/proc/asound/cards", "r");
    if (fp) {
        char line[256];
        while (fgets(line, sizeof(line), fp))
            fputs(line, stdout);
        fclose(fp);
    } else {
        printf("(cannot open /proc/asound/cards: %s)\n", strerror(errno));
    }

    puts("=== ALSA playback PCMs ===");
    int card = -1;
    int found = 0;
    while (snd_card_next(&card) == 0 && card >= 0) {
        char ctlname[32];
        snd_ctl_t *ctl = NULL;
        snprintf(ctlname, sizeof(ctlname), "hw:%d", card);
        int ret = snd_ctl_open(&ctl, ctlname, 0);
        if (ret < 0) {
            printf("  Cannot open %s: %s\n", ctlname, snd_strerror(ret));
            continue;
        }

        snd_ctl_card_info_t *cinfo = NULL;
        snd_ctl_card_info_alloca(&cinfo);
        if (snd_ctl_card_info(ctl, cinfo) == 0) {
            printf("card %d: %s [%s] (%s) driver=%s\n",
                   card,
                   snd_ctl_card_info_get_id(cinfo),
                   snd_ctl_card_info_get_name(cinfo),
                   snd_ctl_card_info_get_longname(cinfo),
                   snd_ctl_card_info_get_driver(cinfo));
        }

        int dev = -1;
        while (snd_ctl_pcm_next_device(ctl, &dev) == 0 && dev >= 0) {
            snd_pcm_info_t *pcminfo = NULL;
            snd_pcm_info_alloca(&pcminfo);
            snd_pcm_info_set_device(pcminfo, (unsigned)dev);
            snd_pcm_info_set_subdevice(pcminfo, 0);
            snd_pcm_info_set_stream(pcminfo, SND_PCM_STREAM_PLAYBACK);
            if (snd_ctl_pcm_info(ctl, pcminfo) == 0) {
                char devname[32];
                snprintf(devname, sizeof(devname), "hw:%d,%d", card, dev);
                printf("  %s: id=\"%s\" name=\"%s\"\n",
                       devname,
                       snd_pcm_info_get_id(pcminfo),
                       snd_pcm_info_get_name(pcminfo));
                probe_pcm_caps(devname);
                found++;
            }
        }
        snd_ctl_close(ctl);
    }

    if (!found)
        puts("No ALSA playback PCM devices found.");
    return 0;
}

static int configure_pcm(snd_pcm_t *pcm, unsigned int *rate_io, unsigned int channels,
                         snd_pcm_uframes_t *period_out, snd_pcm_uframes_t *buffer_out)
{
    snd_pcm_hw_params_t *params = NULL;
    snd_pcm_hw_params_alloca(&params);

    int ret = snd_pcm_hw_params_any(pcm, params);
    if (ret < 0)
        return ret;
    ret = snd_pcm_hw_params_set_access(pcm, params, SND_PCM_ACCESS_RW_INTERLEAVED);
    if (ret < 0)
        return ret;
    ret = snd_pcm_hw_params_set_format(pcm, params, SND_PCM_FORMAT_S16_LE);
    if (ret < 0)
        return ret;
    ret = snd_pcm_hw_params_set_channels(pcm, params, channels);
    if (ret < 0)
        return ret;

    unsigned int target = *rate_io;
    ret = snd_pcm_hw_params_set_rate_near(pcm, params, &target, NULL);
    if (ret < 0)
        return ret;

    snd_pcm_uframes_t period = 1024;
    snd_pcm_uframes_t buffer = 4096;
    ret = snd_pcm_hw_params_set_period_size_near(pcm, params, &period, NULL);
    if (ret < 0)
        return ret;
    ret = snd_pcm_hw_params_set_buffer_size_near(pcm, params, &buffer);
    if (ret < 0)
        return ret;

    ret = snd_pcm_hw_params(pcm, params);
    if (ret < 0)
        return ret;

    *rate_io = target;
    *period_out = period;
    *buffer_out = buffer;
    return 0;
}

static int cmd_tone(int argc, char **argv)
{
    char auto_dev[32];
    const char *devname = NULL;
    unsigned int req_rate = 48000;
    unsigned int seconds = 5;

    if (argc >= 1 && argv[0][0]) {
        devname = argv[0];
    } else if (find_first_playback_pcm(auto_dev, sizeof(auto_dev))) {
        devname = auto_dev;
    } else {
        fprintf(stderr, "p2l-usb-probe: no ALSA playback device found\n");
        return 1;
    }
    if (argc >= 2) {
        long parsed = strtol(argv[1], NULL, 10);
        if (parsed <= 0 || parsed > 192000) {
            fprintf(stderr, "p2l-usb-probe: invalid rate '%s'\n", argv[1]);
            return 2;
        }
        req_rate = (unsigned int)parsed;
    }
    if (argc >= 3) {
        long parsed = strtol(argv[2], NULL, 10);
        if (parsed <= 0 || parsed > 3600) {
            fprintf(stderr, "p2l-usb-probe: invalid duration '%s'\n", argv[2]);
            return 2;
        }
        seconds = (unsigned int)parsed;
    }

    signal(SIGINT, on_signal);
    signal(SIGTERM, on_signal);

    snd_pcm_t *pcm = NULL;
    int ret = snd_pcm_open(&pcm, devname, SND_PCM_STREAM_PLAYBACK, 0);
    if (ret < 0) {
        fprintf(stderr, "p2l-usb-probe: snd_pcm_open(%s) failed: %s\n", devname, snd_strerror(ret));
        return 1;
    }

    unsigned int rate = req_rate;
    const unsigned int channels = 2;
    snd_pcm_uframes_t period = 0, buffer = 0;
    ret = configure_pcm(pcm, &rate, channels, &period, &buffer);
    if (ret < 0) {
        fprintf(stderr, "p2l-usb-probe: configure_pcm(%s, %u Hz) failed: %s\n",
                devname, req_rate, snd_strerror(ret));
        snd_pcm_close(pcm);
        return 1;
    }

    printf("Playing 440 Hz (-12 dBFS) stereo S16_LE on %s at %u Hz for %us (period=%lu buffer=%lu)\n",
           devname, rate, seconds, (unsigned long)period, (unsigned long)buffer);

    const size_t chunk_frames = 1024;
    int16_t buf[1024 * 2];
    const double amp = pow(10.0, -12.0 / 20.0) * 32767.0;
    const double phase_inc = 2.0 * PI * 440.0 / (double)rate;
    double phase = 0.0;
    unsigned long long total_frames = (unsigned long long)rate * (unsigned long long)seconds;
    unsigned long long written_total = 0;
    unsigned int xruns = 0;

    while (!g_stop && written_total < total_frames) {
        unsigned long long remain = total_frames - written_total;
        size_t nframes = remain < chunk_frames ? (size_t)remain : chunk_frames;
        for (size_t i = 0; i < nframes; i++) {
            int16_t sample = (int16_t)(sin(phase) * amp);
            buf[i * 2] = sample;
            buf[i * 2 + 1] = sample;
            phase += phase_inc;
            if (phase >= 2.0 * PI)
                phase -= 2.0 * PI;
        }

        size_t off = 0;
        while (!g_stop && off < nframes) {
            snd_pcm_sframes_t n = snd_pcm_writei(pcm, buf + off * channels, nframes - off);
            if (n > 0) {
                off += (size_t)n;
                written_total += (unsigned long long)n;
            } else if (n == -EPIPE) {
                xruns++;
                ret = snd_pcm_prepare(pcm);
                if (ret < 0) {
                    fprintf(stderr, "p2l-usb-probe: snd_pcm_prepare failed: %s\n", snd_strerror(ret));
                    snd_pcm_close(pcm);
                    return 1;
                }
            } else if (n == -ESTRPIPE) {
                struct timespec delay = { .tv_sec = 0, .tv_nsec = 10000000L };
                while ((ret = snd_pcm_resume(pcm)) == -EAGAIN && !g_stop)
                    nanosleep(&delay, NULL);
                if (ret < 0 && snd_pcm_prepare(pcm) < 0) {
                    fprintf(stderr, "p2l-usb-probe: resume/prepare failed: %s\n", snd_strerror(ret));
                    snd_pcm_close(pcm);
                    return 1;
                }
            } else if (n == -EINTR) {
                continue;
            } else {
                fprintf(stderr, "p2l-usb-probe: snd_pcm_writei failed: %s\n", snd_strerror((int)n));
                snd_pcm_close(pcm);
                return 1;
            }
        }
    }

    ret = g_stop ? snd_pcm_drop(pcm) : snd_pcm_drain(pcm);
    snd_pcm_close(pcm);
    if (ret < 0 || g_stop) {
        fprintf(stderr, "p2l-usb-probe: playback did not finish: %s\n", ret < 0 ? snd_strerror(ret) : "interrupted");
        return 1;
    }

    printf("Done: device=%s rate=%u frames_written=%llu xruns=%u\n",
           devname, rate, written_total, xruns);
    return 0;
}

static void usage(void)
{
    fputs("usage: p2l-usb-probe lsusb|audio-list|tone [hw:C,D] [rate] [seconds]\n", stderr);
}

int main(int argc, char **argv)
{
    if (argc < 2) {
        usage();
        return 2;
    }
    if (!strcmp(argv[1], "lsusb"))
        return cmd_lsusb();
    if (!strcmp(argv[1], "audio-list"))
        return cmd_audio_list();
    if (!strcmp(argv[1], "tone"))
        return cmd_tone(argc - 2, argv + 2);
    usage();
    return 2;
}
