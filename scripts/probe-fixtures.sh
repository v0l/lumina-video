#!/bin/bash
set -euo pipefail

usage() {
    cat >&2 <<EOF
usage: probe-fixtures.sh make DIR
       probe-fixtures.sh make-interlaced DIR
       probe-fixtures.sh serve DIR [PORT]

make writes the lumina-probe playback fixtures into DIR:
  hevc10_hdr10_3840x1604.mkv  HEVC Main10, HDR10 (PQ, BT.2020, mastering display, MaxCLL), 24000/1001 fps
  hevc8_3840x1604.mkv         the same picture in HEVC Main 8 bit, SDR
  h264_1920x1080.mkv          H.264 High 8 bit, 24000/1001 fps
each with AAC stereo audio. Settings from the environment:
  FIXTURE_SECONDS (20)  FIXTURE_BITRATE (20M)  FIXTURE_PRESET (fast)  FIXTURE_WEIGHTP (0)
FIXTURE_WEIGHTP=1 adds HEVC weighted prediction, which the stateless V4L2 decoder refuses.

make-interlaced writes a broadcast style pair into DIR, MPEG-TS with H.264 High and MP2 audio:
  h264_1080i25_tff.ts  1920x1080 interlaced, 25 frames (50 fields) a second, top field first
  h264_1080p25.ts      the same picture progressive at 25 fps, the A/A reference
with FIXTURE_SECONDS (20), FIXTURE_BITRATE (20M) and FIXTURE_PRESET (fast) as above.

serve shares DIR over HTTP with byte range requests (busybox httpd), like a Jellyfin direct stream:
  lumina-probe check http://127.0.0.1:PORT/hevc10_hdr10_3840x1604.mkv --seconds 60 --null-audio --json
EOF
    exit 2
}

seconds=${FIXTURE_SECONDS:-20}
bitrate=${FIXTURE_BITRATE:-20M}
preset=${FIXTURE_PRESET:-fast}
weightp=${FIXTURE_WEIGHTP:-0}
rate=24000/1001
grain=noise=alls=12:allf=t+u

picture() {
    local size=$1
    printf 'testsrc2=s=%s:r=%s:d=%s,%s' "$size" "$rate" "$seconds" "$grain"
}

encode() {
    local out=$1 size=$2
    shift 2
    ffmpeg -hide_banner -loglevel error -y \
        -f lavfi -i "$(picture "$size")" \
        -f lavfi -i "sine=frequency=440:sample_rate=48000:duration=$seconds" \
        -map 0:v -map 1:a -c:a aac -ac 2 -b:a 192k \
        -b:v "$bitrate" -maxrate "$bitrate" -bufsize "$bitrate" -preset "$preset" "$@" -t "$seconds" "$out"
}

make() {
    local dir=$1
    command -v ffmpeg >/dev/null || { echo "ffmpeg is not on PATH" >&2; exit 1; }
    mkdir -p "$dir"
    local x265="weightp=$weightp:weightb=$weightp:log-level=error"
    encode "$dir/hevc10_hdr10_3840x1604.mkv" 3840x1604 \
        -c:v libx265 -profile:v main10 -pix_fmt yuv420p10le \
        -color_primaries bt2020 -color_trc smpte2084 -colorspace bt2020nc -color_range tv \
        -x265-params "$x265:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:range=limited:hdr10=1:master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,1):max-cll=1000,400"
    encode "$dir/hevc8_3840x1604.mkv" 3840x1604 \
        -c:v libx265 -profile:v main -pix_fmt yuv420p \
        -color_primaries bt709 -color_trc bt709 -colorspace bt709 -color_range tv \
        -x265-params "$x265:colorprim=bt709:transfer=bt709:colormatrix=bt709:range=limited"
    encode "$dir/h264_1920x1080.mkv" 1920x1080 \
        -c:v libx264 -profile:v high -pix_fmt yuv420p \
        -color_primaries bt709 -color_trc bt709 -colorspace bt709 -color_range tv \
        -x264-params "colorprim=bt709:transfer=bt709:colormatrix=bt709"
    ls -l "$dir"/*.mkv
}

broadcast() {
    local out=$1 filter=$2
    shift 2
    ffmpeg -hide_banner -loglevel error -y \
        -f lavfi -i "testsrc2=s=1920x1080:r=50:d=$seconds,$grain" \
        -f lavfi -i "sine=frequency=440:sample_rate=48000:duration=$seconds" \
        -map 0:v -map 1:a -c:a mp2 -ac 2 -b:a 192k -vf "$filter" \
        -c:v libx264 -profile:v high -pix_fmt yuv420p \
        -color_primaries bt709 -color_trc bt709 -colorspace bt709 -color_range tv \
        -b:v "$bitrate" -maxrate "$bitrate" -bufsize "$bitrate" -preset "$preset" "$@" -t "$seconds" "$out"
}

make_interlaced() {
    local dir=$1
    command -v ffmpeg >/dev/null || { echo "ffmpeg is not on PATH" >&2; exit 1; }
    mkdir -p "$dir"
    broadcast "$dir/h264_1080i25_tff.ts" "tinterlace=mode=interleave_top,setfield=tff" \
        -flags +ildct+ilme -x264-params "tff=1"
    broadcast "$dir/h264_1080p25.ts" "fps=25"
    local clip
    for clip in "$dir/h264_1080i25_tff.ts" "$dir/h264_1080p25.ts"; do
        ffprobe -v error -select_streams v -show_entries stream=codec_name,field_order,r_frame_rate -of compact "$clip"
    done
}

serve() {
    local dir=$1 port=${2:-8096}
    command -v busybox >/dev/null || { echo "busybox is not on PATH (it serves byte ranges)" >&2; exit 1; }
    echo "serving $dir on http://127.0.0.1:$port/"
    exec busybox httpd -f -p "127.0.0.1:$port" -h "$dir"
}

case ${1:-} in
    make) [ $# -eq 2 ] || usage; make "$2" ;;
    make-interlaced) [ $# -eq 2 ] || usage; make_interlaced "$2" ;;
    serve) [ $# -ge 2 ] && [ $# -le 3 ] || usage; serve "$2" "${3:-8096}" ;;
    *) usage ;;
esac
