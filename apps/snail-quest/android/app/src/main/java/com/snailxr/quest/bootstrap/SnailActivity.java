package com.snailxr.quest.bootstrap;

import android.Manifest;
import android.app.NativeActivity;
import android.content.Context;
import android.content.Intent;
import android.content.pm.ApplicationInfo;
import android.content.pm.PackageManager;
import android.media.MediaCodecInfo;
import android.media.MediaCodecList;
import android.media.MediaFormat;
import android.net.wifi.WifiManager;
import android.os.Build;
import android.os.Bundle;
import android.util.Log;

import java.util.Arrays;

/** NativeActivity host plus low-latency Wi-Fi lock and bounded M8 runtime capability inventory. */
public final class SnailActivity extends NativeActivity {
    private static final String TAG = "SnailXR";
    private static final String AVC_MIME = MediaFormat.MIMETYPE_VIDEO_AVC;
    private static final int REPORT_LIMIT = 32;
    private static final int REQUEST_RECORD_AUDIO = 1001;
    private static final String LAB_STOP_EXTRA = "snailxr_lab_stop";
    private WifiManager.WifiLock wifiLock;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        if (!finishDebugLabRun(getIntent())) {
            acquireLowLatencyWifiLock();
            ensureRecordAudioPermission();
            reportAvcDecoder();
        }
    }

    private void ensureRecordAudioPermission() {
        try {
            if (checkSelfPermission(Manifest.permission.RECORD_AUDIO)
                    != PackageManager.PERMISSION_GRANTED) {
                requestPermissions(
                        new String[]{Manifest.permission.RECORD_AUDIO},
                        REQUEST_RECORD_AUDIO);
            }
        } catch (RuntimeException error) {
            Log.w(TAG, "Unable to request RECORD_AUDIO permission: " + error.getMessage());
        }
    }

    @Override
    public void onRequestPermissionsResult(
            int requestCode, String[] permissions, int[] grantResults) {
        super.onRequestPermissionsResult(requestCode, permissions, grantResults);
        if (requestCode == REQUEST_RECORD_AUDIO) {
            boolean granted = grantResults != null
                    && grantResults.length > 0
                    && grantResults[0] == PackageManager.PERMISSION_GRANTED;
            Log.i(TAG, "RECORD_AUDIO permission result: granted=" + granted);
        }
    }

    @Override
    protected void onResume() {
        super.onResume();
        if (!isFinishing()) {
            acquireLowLatencyWifiLock();
        }
    }

    @Override
    protected void onPause() {
        releaseLowLatencyWifiLock();
        super.onPause();
    }

    @Override
    protected void onDestroy() {
        releaseLowLatencyWifiLock();
        super.onDestroy();
    }

    private void acquireLowLatencyWifiLock() {
        try {
            if (wifiLock == null) {
                WifiManager wm = (WifiManager) getApplicationContext().getSystemService(Context.WIFI_SERVICE);
                if (wm == null) {
                    return;
                }
                int mode = Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q
                        ? WifiManager.WIFI_MODE_FULL_LOW_LATENCY
                        : WifiManager.WIFI_MODE_FULL_HIGH_PERF;
                wifiLock = wm.createWifiLock(mode, "SnailXR:LowLatency");
                wifiLock.setReferenceCounted(false);
            }
            if (!wifiLock.isHeld()) {
                wifiLock.acquire();
                Log.i(TAG, "Acquired low-latency Wi-Fi lock");
            }
        } catch (RuntimeException error) {
            Log.w(TAG, "Unable to acquire low-latency Wi-Fi lock: " + error.getMessage());
        }
    }

    private void releaseLowLatencyWifiLock() {
        try {
            if (wifiLock != null && wifiLock.isHeld()) {
                wifiLock.release();
                Log.i(TAG, "Released low-latency Wi-Fi lock");
            }
        } catch (RuntimeException error) {
            Log.w(TAG, "Unable to release low-latency Wi-Fi lock: " + error.getMessage());
        }
    }

    @Override
    protected void onNewIntent(Intent intent) {
        super.onNewIntent(intent);
        setIntent(intent);
        finishDebugLabRun(intent);
    }

    /** Exercise NativeActivity destruction, not process kill. Debug APKs only. */
    private boolean finishDebugLabRun(Intent intent) {
        boolean debuggable = (getApplicationInfo().flags & ApplicationInfo.FLAG_DEBUGGABLE) != 0;
        if (debuggable && intent != null && intent.getBooleanExtra(LAB_STOP_EXTRA, false)) {
            Log.i(TAG, "CAL5 debug lab finish requested; native owner must emit cleanup report");
            finish();
            return true;
        }
        return false;
    }

    private static void reportAvcDecoder() {
        MediaCodecInfo selected = null;
        for (MediaCodecInfo info : new MediaCodecList(MediaCodecList.ALL_CODECS).getCodecInfos()) {
            if (info.isEncoder() || !supportsType(info, AVC_MIME)) {
                continue;
            }
            if (selected == null || "c2.qti.avc.decoder".equals(info.getName())) {
                selected = info;
            }
            if ("c2.qti.avc.decoder".equals(info.getName())) {
                break;
            }
        }
        if (selected == null) {
            Log.e(TAG, "M8 AVC runtime capabilities failed: no decoder");
            return;
        }

        try {
            MediaCodecInfo.CodecCapabilities caps = selected.getCapabilitiesForType(AVC_MIME);
            MediaCodecInfo.VideoCapabilities video = caps.getVideoCapabilities();
            boolean baselineLevel3 = false;
            int profileCount = Math.min(caps.profileLevels.length, REPORT_LIMIT);
            int[] profiles = new int[profileCount * 2];
            for (int index = 0; index < profileCount; index++) {
                MediaCodecInfo.CodecProfileLevel item = caps.profileLevels[index];
                profiles[index * 2] = item.profile;
                profiles[index * 2 + 1] = item.level;
                baselineLevel3 |= item.profile == MediaCodecInfo.CodecProfileLevel.AVCProfileBaseline
                        && item.level >= MediaCodecInfo.CodecProfileLevel.AVCLevel3;
            }
            int[] colors = Arrays.copyOf(caps.colorFormats,
                    Math.min(caps.colorFormats.length, REPORT_LIMIT));
            MediaFormat fixture = MediaFormat.createVideoFormat(AVC_MIME, 320, 180);
            fixture.setInteger(MediaFormat.KEY_FRAME_RATE, 30);
            fixture.setInteger(MediaFormat.KEY_PROFILE,
                    MediaCodecInfo.CodecProfileLevel.AVCProfileBaseline);
            fixture.setInteger(MediaFormat.KEY_LEVEL,
                    MediaCodecInfo.CodecProfileLevel.AVCLevel3);
            boolean lowLatency = Build.VERSION.SDK_INT >= 30
                    && caps.isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency);

            Log.i(TAG, "M8 AVC runtime capabilities passed: name=" + selected.getName()
                    + " canonical=" + selected.getCanonicalName()
                    + " hardware=" + selected.isHardwareAccelerated()
                    + " software=" + selected.isSoftwareOnly()
                    + " vendor=" + selected.isVendor()
                    + " max_instances=" + caps.getMaxSupportedInstances()
                    + " low_latency=" + lowLatency
                    + " baseline_level3=" + baselineLevel3
                    + " fixture_supported=" + caps.isFormatSupported(fixture)
                    + " width_range=" + video.getSupportedWidths()
                    + " height_range=" + video.getSupportedHeights()
                    + " width_alignment=" + video.getWidthAlignment()
                    + " height_alignment=" + video.getHeightAlignment()
                    + " bitrate_range=" + video.getBitrateRange()
                    + " frame_rate_range=" + video.getSupportedFrameRates()
                    + " size_rate_320x180_30=" + video.areSizeAndRateSupported(320, 180, 30.0)
                    + " size_rate_1920x1080_72=" + video.areSizeAndRateSupported(1920, 1080, 72.0)
                    + " size_rate_1920x1080_90=" + video.areSizeAndRateSupported(1920, 1080, 90.0)
                    + " size_rate_3664x1920_90=" + video.areSizeAndRateSupported(3664, 1920, 90.0)
                    + " profile_level_pairs=" + Arrays.toString(profiles)
                    + " profile_level_total=" + caps.profileLevels.length
                    + " color_formats=" + Arrays.toString(colors)
                    + " color_format_total=" + caps.colorFormats.length);
        } catch (RuntimeException error) {
            Log.e(TAG, "M8 AVC runtime capabilities failed for " + selected.getName(), error);
        }
    }

    private static boolean supportsType(MediaCodecInfo info, String mime) {
        for (String type : info.getSupportedTypes()) {
            if (mime.equalsIgnoreCase(type)) {
                return true;
            }
        }
        return false;
    }
}
