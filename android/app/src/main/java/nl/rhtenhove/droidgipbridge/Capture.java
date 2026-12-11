package nl.rhtenhove.droidgipbridge;

import android.annotation.SuppressLint;
import android.app.Application;
import android.app.Instrumentation;
import android.content.Context;
import android.content.ContextWrapper;
import android.content.pm.ApplicationInfo;
import android.media.AudioFormat;
import android.media.AudioRecord;
import android.media.MediaRecorder;
import android.os.Build;
import android.os.Looper;

import java.io.FileDescriptor;
import java.io.FileOutputStream;
import java.io.IOException;
import java.io.OutputStream;
import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.Method;

/**
 * Records what the device plays and writes it to stdout as raw PCM: 48 kHz,
 * 16-bit little-endian, stereo. Not part of the app at runtime: the helper
 * runs it as the shell user, which holds CAPTURE_AUDIO_OUTPUT, with
 *
 * <pre>CLASSPATH=&lt;this APK&gt; app_process / nl.rhtenhove.droidgipbridge.Capture</pre>
 *
 * It records REMOTE_SUBMIX, so while it runs the device's own output is
 * silent: the sound goes to the controller instead. It stops when stdout is
 * closed (the helper stopped reading) or when it is killed.
 *
 * The runtime set-up (a bound ActivityThread that names the shell package, and
 * the Android 11 foreground workaround) is adapted from scrcpy's server,
 * Workarounds.java and AudioDirectCapture.java (Apache-2.0, see NOTICE).
 */
public final class Capture {
    private static final int SAMPLE_RATE = 48000;
    /** 10 ms of audio per write. */
    private static final int CHUNK = SAMPLE_RATE / 100 * 2 * 2;
    private static final String SHELL = "com.android.shell";

    private Capture() {}

    public static void main(String[] args) {
        try {
            capture(args.length > 0 && args[0].equals("--foreground"));
        } catch (Throwable t) {
            System.err.println("capture: " + t);
            // Audio threads would keep the VM alive.
            System.exit(1);
        }
        System.exit(0);
    }

    private static void capture(boolean foreground) throws Exception {
        Looper.prepareMainLooper();
        bindShellPackage();

        AudioRecord recorder = startRecording(foreground);
        OutputStream out = new FileOutputStream(FileDescriptor.out);
        byte[] buf = new byte[CHUNK];
        try {
            while (true) {
                int n = recorder.read(buf, 0, buf.length);
                if (n < 0) {
                    System.err.println("capture: read failed: " + n);
                    break;
                }
                out.write(buf, 0, n);
            }
        } catch (IOException e) {
            // The helper closed the pipe: done.
        } finally {
            recorder.release();
        }
    }

    /** A system context that presents itself as the shell package. */
    private static final class ShellContext extends ContextWrapper {
        ShellContext(Context base) {
            super(base);
        }

        @Override
        public String getPackageName() {
            return SHELL;
        }

        @Override
        public String getOpPackageName() {
            return SHELL;
        }

        @Override
        public Context getApplicationContext() {
            return this;
        }
    }

    /**
     * AudioRecord takes its op package name from the current ActivityThread
     * (its bound application info, and its Application). app_process has
     * neither, so create both, naming the shell package that our uid (2000)
     * owns; otherwise AppOps refuses the recording.
     */
    @SuppressLint({"PrivateApi", "DiscouragedPrivateApi", "SoonBlockedPrivateApi"})
    private static void bindShellPackage() throws ReflectiveOperationException {
        Class<?> threadClass = Class.forName("android.app.ActivityThread");
        Constructor<?> threadCtor = threadClass.getDeclaredConstructor();
        threadCtor.setAccessible(true);
        Object thread = threadCtor.newInstance();
        Field current = threadClass.getDeclaredField("sCurrentActivityThread");
        current.setAccessible(true);
        current.set(null, thread);
        Field system = threadClass.getDeclaredField("mSystemThread");
        system.setAccessible(true);
        system.setBoolean(thread, true);

        Class<?> bindClass = Class.forName("android.app.ActivityThread$AppBindData");
        Constructor<?> bindCtor = bindClass.getDeclaredConstructor();
        bindCtor.setAccessible(true);
        Object bindData = bindCtor.newInstance();
        ApplicationInfo info = new ApplicationInfo();
        info.packageName = SHELL;
        Field appInfo = bindClass.getDeclaredField("appInfo");
        appInfo.setAccessible(true);
        appInfo.set(bindData, info);
        Field bound = threadClass.getDeclaredField("mBoundApplication");
        bound.setAccessible(true);
        bound.set(thread, bindData);

        Method systemContext = threadClass.getDeclaredMethod("getSystemContext");
        Context base = (Context) systemContext.invoke(thread);
        Application app = Instrumentation.newApplication(Application.class, new ShellContext(base));
        Field initial = threadClass.getDeclaredField("mInitialApplication");
        initial.setAccessible(true);
        initial.set(thread, app);
    }

    // REMOTE_SUBMIX is left out of the AudioSource annotation on purpose: only
    // holders of CAPTURE_AUDIO_OUTPUT (system, shell) may use it.
    @SuppressLint({"MissingPermission", "WrongConstant"})
    private static AudioRecord newRecorder() {
        int min = AudioRecord.getMinBufferSize(
                SAMPLE_RATE, AudioFormat.CHANNEL_IN_STEREO, AudioFormat.ENCODING_PCM_16BIT);
        return new AudioRecord.Builder()
                .setAudioSource(MediaRecorder.AudioSource.REMOTE_SUBMIX)
                .setAudioFormat(new AudioFormat.Builder()
                        .setSampleRate(SAMPLE_RATE)
                        .setChannelMask(AudioFormat.CHANNEL_IN_STEREO)
                        .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                        .build())
                .setBufferSizeInBytes(Math.max(min, 4 * CHUNK))
                .build();
    }

    /**
     * Android 11 only lets a uid start recording while it holds the
     * foreground microphone capability, which in practice means an activity
     * of that uid on screen; even app-op mode "allow" is refused otherwise.
     * With an activity of the shell package in front, this process (uid 2000
     * too) qualifies. Once recording has started it goes on in the
     * background, so the activity is closed again straight away: it shows for
     * a fraction of a second. Later Android versions don't need this.
     */
    private static AudioRecord startRecording(boolean foreground) throws Exception {
        boolean android11 = foreground && Build.VERSION.SDK_INT == 30;
        // Android checks the foreground rule both when the recorder is
        // created and when it starts, so do both once the activity is up.
        Exception last = null;
        try {
            if (android11) {
                run("am", "start", "--activity-no-animation", "-n", SHELL + "/.HeapDumpActivity");
            }
            for (int attempt = 1; attempt <= 40; attempt++) {
                AudioRecord r = null;
                try {
                    r = newRecorder();
                    r.startRecording();
                    if (r.getRecordingState() == AudioRecord.RECORDSTATE_RECORDING) {
                        System.err.println("capture: recording started on attempt " + attempt);
                        return r;
                    }
                } catch (UnsupportedOperationException | IllegalStateException e) {
                    last = e;
                }
                if (r != null) {
                    r.release();
                }
                Thread.sleep(25);
            }
        } finally {
            if (android11) {
                run("am", "force-stop", SHELL);
            }
        }
        throw new IllegalStateException("recording refused"
                + (android11 ? "" : " (Android 11 needs --foreground)"), last);
    }

    private static void run(String... cmd) throws IOException, InterruptedException {
        Process p = new ProcessBuilder(cmd).redirectErrorStream(true).start();
        byte[] sink = new byte[1024];
        while (p.getInputStream().read(sink) >= 0) {
            // discard the output
        }
        p.waitFor();
    }
}
