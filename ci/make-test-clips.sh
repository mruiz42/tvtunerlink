#!/usr/bin/env bash
# Generate the MPEG-TS test clips the video tests and the fake tuner use:
#   ci/make-test-clips.sh [OUT_DIR]        (default: testdata/clips; existing clips are kept)
#
# Needs a full FFmpeg CLI with libx264 and the tinterlace filter. Both are GPL, which is
# fine here: these clips are test data, generated locally or in CI and never committed or
# shipped. Options stick to ones FFmpeg 4.4 (Ubuntu 22.04) and 9.x both support.
#
# Clips (20 s each):
#   mpeg2_1080i_ac3_51.ts  1080i MPEG-2, 3 AC-3 tracks: 5.1 eng (a different tone per
#                          channel, centre 1 kHz), stereo spa, stereo eng described video
#   mpeg2_480i_ac3_20.ts   480i MPEG-2 16:9 (SAR 32:27), stereo AC-3
#   h264_720p_ac3.ts       720p59.94 H.264 (3 B-frames), stereo AC-3
#   avsync_720p.ts         black, a white box for 50 ms every 2 s + a 1 kHz beep in the
#                          same 50 ms (lip-sync check); H.264 + AC-3
#   wrap_480i.ts           480i with timestamps crossing the 33-bit PTS wrap (~8.7 s in)
#   discont_layout.ts      10 s stereo AC-3 then 10 s 5.1 AC-3, timestamps restarting
set -euo pipefail

out="${1:-testdata/clips}"
mkdir -p "$out"
ff=(ffmpeg -nostdin -hide_banner -loglevel error -y)
secs=20
rate=60000/1001
# 59.94p source → 29.97i, top field first, coded as interlaced MPEG-2.
interlace=(-vf "tinterlace=interleave_top,setfield=tff" -flags +ilme+ildct)
mpeg2=(-c:v mpeg2video -b:v 12M -maxrate 15M -bufsize 3M -bf 2)
tones51="0.3*sin(2*PI*300*t)|0.3*sin(2*PI*400*t)|0.3*sin(2*PI*1000*t)|0.1*sin(2*PI*60*t)|0.3*sin(2*PI*500*t)|0.3*sin(2*PI*600*t)"
stereo="0.3*sin(2*PI*440*t)|0.3*sin(2*PI*660*t)"

make() { # name, then ffmpeg arguments
    local name="$1"
    shift
    if [ -s "$out/$name" ]; then
        echo "kept $out/$name"
        return
    fi
    "${ff[@]}" "$@" -f mpegts "$out/$name.tmp"
    mv "$out/$name.tmp" "$out/$name"
    echo "made $out/$name"
}

make mpeg2_1080i_ac3_51.ts \
    -f lavfi -i "testsrc2=size=1920x1080:rate=$rate" \
    -f lavfi -i "aevalsrc=$tones51:s=48000:c=5.1" \
    -f lavfi -i "aevalsrc=$stereo:s=48000:c=stereo" \
    -f lavfi -i "aevalsrc=0.2*sin(2*PI*880*t)|0.2*sin(2*PI*880*t):s=48000:c=stereo" \
    -map 0:v -map 1:a -map 2:a -map 3:a -t $secs \
    "${interlace[@]}" "${mpeg2[@]}" -g 15 \
    -c:a ac3 -b:a:0 384k -b:a:1 192k -b:a:2 192k \
    -metadata:s:a:0 language=eng -metadata:s:a:1 language=spa -metadata:s:a:2 language=eng \
    -disposition:a:2 visual_impaired

make mpeg2_480i_ac3_20.ts \
    -f lavfi -i "testsrc2=size=720x480:rate=$rate" \
    -f lavfi -i "aevalsrc=$stereo:s=48000:c=stereo" \
    -t $secs "${interlace[@]}" "${mpeg2[@]}" -g 30 -aspect 16:9 \
    -c:a ac3 -b:a 192k -metadata:s:a:0 language=eng

make h264_720p_ac3.ts \
    -f lavfi -i "testsrc2=size=1280x720:rate=$rate" \
    -f lavfi -i "aevalsrc=$stereo:s=48000:c=stereo" \
    -t $secs -c:v libx264 -preset veryfast -pix_fmt yuv420p -bf 3 -g 60 -b:v 6M \
    -c:a ac3 -b:a 192k -metadata:s:a:0 language=eng

make avsync_720p.ts \
    -f lavfi -i "color=c=black:size=1280x720:rate=$rate" \
    -f lavfi -i "aevalsrc=if(lt(mod(t\,2)\,0.05)\,0.8*sin(2*PI*1000*t)\,0)|if(lt(mod(t\,2)\,0.05)\,0.8*sin(2*PI*1000*t)\,0):s=48000:c=stereo" \
    -t $secs -vf "drawbox=x=440:y=160:w=400:h=400:color=white:t=fill:enable='lt(mod(t,2),0.05)'" \
    -c:v libx264 -preset veryfast -pix_fmt yuv420p -bf 3 -g 60 -b:v 4M \
    -c:a ac3 -b:a 192k -metadata:s:a:0 language=eng

make wrap_480i.ts \
    -f lavfi -i "testsrc2=size=720x480:rate=$rate" \
    -f lavfi -i "aevalsrc=$stereo:s=48000:c=stereo" \
    -t $secs "${interlace[@]}" "${mpeg2[@]}" -g 30 -aspect 16:9 \
    -c:a ac3 -b:a 192k -output_ts_offset 95435

if [ ! -s "$out/discont_layout.ts" ]; then
    tmp="$(mktemp -d)"
    trap 'rm -rf "$tmp"' EXIT
    "${ff[@]}" -f lavfi -i "testsrc2=size=720x480:rate=$rate" \
        -f lavfi -i "aevalsrc=$stereo:s=48000:c=stereo" \
        -t 10 "${interlace[@]}" "${mpeg2[@]}" -g 30 -aspect 16:9 \
        -c:a ac3 -b:a 192k -f mpegts "$tmp/a.ts"
    "${ff[@]}" -f lavfi -i "testsrc2=size=720x480:rate=$rate" \
        -f lavfi -i "aevalsrc=$tones51:s=48000:c=5.1" \
        -t 10 "${interlace[@]}" "${mpeg2[@]}" -g 30 -aspect 16:9 \
        -c:a ac3 -b:a 384k -f mpegts "$tmp/b.ts"
    # Plain concatenation: the second half restarts its timestamps, like a splice.
    cat "$tmp/a.ts" "$tmp/b.ts" > "$out/discont_layout.ts"
    echo "made $out/discont_layout.ts"
else
    echo "kept $out/discont_layout.ts"
fi
