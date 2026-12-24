#include <stdint.h>
#include <stdlib.h>

#include <vpx/vp8cx.h>
#include <vpx/vp8dx.h>
#include <vpx/vpx_decoder.h>
#include <vpx/vpx_encoder.h>

struct remowt_encoder {
	vpx_codec_ctx_t codec;
	vpx_codec_enc_cfg_t config;
};

struct remowt_picture {
	const uint8_t *planes[3];
	int strides[3];
	unsigned int width;
	unsigned int height;
};

void remowt_encoder_free(struct remowt_encoder *encoder) {
	vpx_codec_destroy(&encoder->codec);
	free(encoder);
}

struct remowt_encoder *remowt_encoder_new(unsigned int width, unsigned int height, unsigned int threads, unsigned int kbit) {
	struct remowt_encoder *encoder = calloc(1, sizeof(*encoder));
	if (!encoder)
		return NULL;
	vpx_codec_iface_t *vp9 = vpx_codec_vp9_cx();
	vpx_codec_enc_cfg_t *config = &encoder->config;
	if (vpx_codec_enc_config_default(vp9, config, 0)) {
		free(encoder);
		return NULL;
	}
	config->g_w = width;
	config->g_h = height;
	config->g_threads = threads;
	config->g_timebase.num = 1;
	config->g_timebase.den = 1000;
	config->g_lag_in_frames = 0;
	config->g_error_resilient = 0;
	config->rc_end_usage = VPX_CBR;
	config->rc_target_bitrate = kbit;
	config->rc_dropframe_thresh = 0;
	config->rc_resize_allowed = 0;
	config->rc_min_quantizer = 4;
	config->rc_max_quantizer = 56;
	config->rc_undershoot_pct = 50;
	config->rc_overshoot_pct = 50;
	config->rc_buf_initial_sz = 300;
	config->rc_buf_optimal_sz = 400;
	config->rc_buf_sz = 600;
	config->kf_mode = VPX_KF_DISABLED;
	if (vpx_codec_enc_init(&encoder->codec, vp9, config, 0)) {
		free(encoder);
		return NULL;
	}
	int tiles = threads >= 4 ? 2 : threads >= 2 ? 1 : 0;
	if (vpx_codec_control(&encoder->codec, VP8E_SET_CPUUSED, 8)
	    || vpx_codec_control(&encoder->codec, VP9E_SET_TILE_COLUMNS, tiles)
	    || vpx_codec_control(&encoder->codec, VP9E_SET_ROW_MT, 1)
	    || vpx_codec_control(&encoder->codec, VP9E_SET_AQ_MODE, 3)
	    || vpx_codec_control(&encoder->codec, VP8E_SET_MAX_INTRA_BITRATE_PCT, 600)
	    || vpx_codec_control(&encoder->codec, VP9E_SET_COLOR_SPACE, VPX_CS_BT_709)
	    || vpx_codec_control(&encoder->codec, VP9E_SET_COLOR_RANGE, VPX_CR_FULL_RANGE)) {
		remowt_encoder_free(encoder);
		return NULL;
	}
	return encoder;
}

int remowt_encoder_bitrate(struct remowt_encoder *encoder, unsigned int kbit) {
	encoder->config.rc_target_bitrate = kbit;
	return vpx_codec_enc_config_set(&encoder->codec, &encoder->config);
}

int remowt_encoder_encode(struct remowt_encoder *encoder, const uint8_t *pixels, int64_t at, unsigned long lasts, const uint8_t **data, size_t *len) {
	vpx_image_t image;
	if (!vpx_img_wrap(&image, VPX_IMG_FMT_I420, encoder->config.g_w, encoder->config.g_h, 1, (unsigned char *)pixels))
		return -1;
	image.cs = VPX_CS_BT_709;
	image.range = VPX_CR_FULL_RANGE;
	int failed = vpx_codec_encode(&encoder->codec, &image, at, lasts, 0, VPX_DL_REALTIME);
	if (failed)
		return failed;
	vpx_codec_iter_t iter = NULL;
	const vpx_codec_cx_pkt_t *packet;
	while ((packet = vpx_codec_get_cx_data(&encoder->codec, &iter))) {
		if (packet->kind == VPX_CODEC_CX_FRAME_PKT) {
			*data = packet->data.frame.buf;
			*len = packet->data.frame.sz;
			return 0;
		}
	}
	return -1;
}

vpx_codec_ctx_t *remowt_decoder_new(unsigned int threads) {
	vpx_codec_ctx_t *decoder = calloc(1, sizeof(*decoder));
	if (!decoder)
		return NULL;
	vpx_codec_dec_cfg_t config = { .threads = threads };
	if (vpx_codec_dec_init(decoder, vpx_codec_vp9_dx(), &config, 0)) {
		free(decoder);
		return NULL;
	}
	return decoder;
}

void remowt_decoder_free(vpx_codec_ctx_t *decoder) {
	vpx_codec_destroy(decoder);
	free(decoder);
}

int remowt_decoder_decode(vpx_codec_ctx_t *decoder, const uint8_t *data, unsigned int len, struct remowt_picture *picture) {
	int failed = vpx_codec_decode(decoder, data, len, NULL, 0);
	if (failed)
		return failed;
	vpx_codec_iter_t iter = NULL;
	const vpx_image_t *image = vpx_codec_get_frame(decoder, &iter);
	if (!image || image->fmt != VPX_IMG_FMT_I420 || image->bit_depth != 8)
		return -1;
	for (int plane = 0; plane < 3; plane++) {
		picture->planes[plane] = image->planes[plane];
		picture->strides[plane] = image->stride[plane];
	}
	picture->width = image->d_w;
	picture->height = image->d_h;
	return 0;
}
