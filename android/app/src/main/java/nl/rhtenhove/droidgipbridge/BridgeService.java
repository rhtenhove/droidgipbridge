package nl.rhtenhove.droidgipbridge;

import android.annotation.SuppressLint;
import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;
import android.content.IntentFilter;
import android.content.SharedPreferences;
import android.content.pm.ServiceInfo;
import android.hardware.usb.UsbConstants;
import android.hardware.usb.UsbDevice;
import android.hardware.usb.UsbDeviceConnection;
import android.hardware.usb.UsbEndpoint;
import android.hardware.usb.UsbInterface;
import android.hardware.usb.UsbManager;
import android.os.Build;
import android.os.IBinder;
import android.os.VibrationEffect;
import android.os.Vibrator;
import android.view.InputDevice;
import android.util.Log;

/**
 * Keeps the bridge running: finds a GIP controller, gets USB permission, claims
 * its GIP interface and hands it to the Rust session, which forwards input to
 * the helper.
 *
 * Started by the app itself, and by the start script through
 * {@code am start-foreground-service ... --es token <t> [--ei port <n>]},
 * which is how the helper's token reaches the app. {@code --ei tone <ms>
 * [--ei freq <Hz>]} plays a test tone into the controller's headset jack.
 */
public class BridgeService extends Service {
    private static final String TAG = "droidgipbridge";
    private static final String CHANNEL = "bridge";
    private static final int NOTIFICATION_ID = 1;
    private static final String ACTION_PERMISSION = "nl.rhtenhove.droidgipbridge.USB_PERMISSION";
    private static final int DEFAULT_PORT = 27183;

    /** Last status line, shown by MainActivity. */
    static volatile String status = "not started";

    private static final int VENDOR_8BITDO = 0x2dc8;

    private UsbManager usb;
    /** Device last sent the Xbox 360 greeting, so it is greeted once per attach. */
    private String greeted;
    private UsbDevice device;
    private UsbDeviceConnection connection;
    private UsbInterface claimed;
    /**
     * GIP power mode sent when the device goes to sleep. "Sleep", not "off"
     * (0x04): the 8BitDo restarts and reconnects on "off", but stays off on
     * "sleep" until its Xbox button is pressed.
     */
    private static final int POWER_SLEEP = 0x01;

    private long session;

    private final BroadcastReceiver receiver = new BroadcastReceiver() {
        @Override
        public void onReceive(Context context, Intent intent) {
            String action = intent.getAction();
            if (Intent.ACTION_SCREEN_OFF.equals(action)) {
                // The device is going to sleep: switch the controller off too,
                // as a console does. Its receiver then leaves the USB bus until
                // the controller is switched on again.
                if (session != 0) {
                    Log.i(TAG, "going to sleep, switching the controller off");
                    Bridge.nativePower(session, POWER_SLEEP);
                }
            } else if (UsbManager.ACTION_USB_DEVICE_DETACHED.equals(action)) {
                UsbDevice gone = Build.VERSION.SDK_INT >= 33
                        ? intent.getParcelableExtra(UsbManager.EXTRA_DEVICE, UsbDevice.class)
                        : legacyDevice(intent);
                if (gone != null && device != null && gone.getDeviceName().equals(device.getDeviceName())) {
                    stopSession("controller unplugged");
                }
            } else {
                // Permission answered or a device attached: try again.
                startSession();
            }
        }
    };

    // Before Android 13 there is no export flag. A spoofed USB_PERMISSION
    // broadcast would only make the service re-check the real permission.
    @SuppressLint("UnspecifiedRegisterReceiverFlag")
    private void registerLegacy(IntentFilter filter) {
        registerReceiver(receiver, filter);
    }

    @SuppressWarnings("deprecation")
    private static UsbDevice legacyDevice(Intent intent) {
        return intent.getParcelableExtra(UsbManager.EXTRA_DEVICE);
    }

    @Override
    public void onCreate() {
        super.onCreate();
        usb = getSystemService(UsbManager.class);
        NotificationManager nm = getSystemService(NotificationManager.class);
        nm.createNotificationChannel(new NotificationChannel(
                CHANNEL, getString(R.string.channel_name), NotificationManager.IMPORTANCE_LOW));
        IntentFilter filter = new IntentFilter();
        filter.addAction(ACTION_PERMISSION);
        filter.addAction(UsbManager.ACTION_USB_DEVICE_ATTACHED);
        filter.addAction(UsbManager.ACTION_USB_DEVICE_DETACHED);
        filter.addAction(Intent.ACTION_SCREEN_OFF);
        if (Build.VERSION.SDK_INT >= 33) {
            registerReceiver(receiver, filter, Context.RECEIVER_NOT_EXPORTED);
        } else {
            registerLegacy(filter);
        }
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        if (intent != null && intent.getBooleanExtra("stop", false)) {
            // Before an update: end the session cleanly (USB released, audio
            // and rumble stopped, virtual pad removed) instead of having the
            // package manager kill the process in the middle of it.
            goForeground(); // a foreground-service start must call this
            stopSession("stopped");
            stopForeground(STOP_FOREGROUND_REMOVE);
            stopSelf();
            return START_NOT_STICKY;
        }
        if (intent != null && intent.hasExtra("token")) {
            prefs().edit()
                    .putString("token", intent.getStringExtra("token"))
                    .putInt("port", intent.getIntExtra("port", DEFAULT_PORT))
                    .apply();
            // A new token means a restarted helper: reconnect with it.
            stopSession("new helper token");
        }
        goForeground();
        startSession();
        if (intent != null && intent.hasExtra("tone")) {
            int ms = intent.getIntExtra("tone", 2000);
            int freq = intent.getIntExtra("freq", 440);
            if (session == 0) {
                Log.w(TAG, "tone requested, but no controller is bridged");
            } else if (!Bridge.nativeTone(session, freq, ms)) {
                Log.w(TAG, "tone request rejected");
            }
        }
        if (intent != null && intent.hasExtra("power")) {
            // Test command: --ei power <GIP power mode>
            if (session == 0 || !Bridge.nativePower(session, intent.getIntExtra("power", POWER_SLEEP))) {
                Log.w(TAG, "power mode request rejected");
            }
        }
        if (intent != null && intent.hasExtra("rumble")) {
            testRumble(intent.getIntExtra("rumble", 500));
        }
        return START_STICKY;
    }

    /**
     * Vibrate the virtual pad through Android's input device vibrator, as a
     * game would: tests the whole path (system, helper, app, controller).
     */
    private void testRumble(int ms) {
        for (int id : InputDevice.getDeviceIds()) {
            InputDevice dev = InputDevice.getDevice(id);
            if (dev == null || dev.getVendorId() != 0x045e || dev.getProductId() != 0x028e) {
                continue;
            }
            Vibrator v = Build.VERSION.SDK_INT >= 31
                    ? dev.getVibratorManager().getDefaultVibrator()
                    : legacyVibrator(dev);
            if (v.hasVibrator()) {
                Log.i(TAG, "test rumble for " + ms + " ms on " + dev.getName());
                v.vibrate(VibrationEffect.createOneShot(ms, VibrationEffect.DEFAULT_AMPLITUDE));
                return;
            }
        }
        Log.w(TAG, "test rumble: no virtual pad with a vibrator");
    }

    @SuppressWarnings("deprecation")
    private static Vibrator legacyVibrator(InputDevice dev) {
        return dev.getVibrator();
    }

    private SharedPreferences prefs() {
        return getSharedPreferences("bridge", MODE_PRIVATE);
    }

    private void goForeground() {
        Notification n = new Notification.Builder(this, CHANNEL)
                .setContentTitle(getString(R.string.app_name))
                .setContentText(status)
                .setSmallIcon(android.R.drawable.stat_sys_data_bluetooth)
                .setOngoing(true)
                .build();
        startForeground(NOTIFICATION_ID, n, ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE);
    }

    private void setStatus(String s) {
        status = s;
        Log.i(TAG, s);
        goForeground();
    }

    /** The first interface of a GIP device: class 255, subclass 71, protocol 208. */
    static UsbInterface gipInterface(UsbDevice d) {
        for (int i = 0; i < d.getInterfaceCount(); i++) {
            UsbInterface intf = d.getInterface(i);
            if (intf.getInterfaceClass() == UsbConstants.USB_CLASS_VENDOR_SPEC
                    && intf.getInterfaceSubclass() == 71
                    && intf.getInterfaceProtocol() == 208
                    && intf.getEndpointCount() >= 2) {
                return intf;
            }
        }
        return null;
    }

    /**
     * The Xbox 360 interface (class 255, subclass 93, protocol 1) of an 8BitDo
     * receiver. These start in Xbox 360 mode and switch to GIP only once the
     * host greets them like a Windows or newer Linux Xbox 360 driver does.
     */
    static UsbInterface xbox360Interface(UsbDevice d) {
        if (d.getVendorId() != VENDOR_8BITDO) {
            return null;
        }
        for (int i = 0; i < d.getInterfaceCount(); i++) {
            UsbInterface intf = d.getInterface(i);
            if (intf.getInterfaceClass() == UsbConstants.USB_CLASS_VENDOR_SPEC
                    && intf.getInterfaceSubclass() == 93
                    && intf.getInterfaceProtocol() == 1) {
                return intf;
            }
        }
        return null;
    }

    /**
     * Send what Linux xpad sends when it opens an Xbox 360 pad: the vendor
     * "magic" control request, then an LED command. The receiver then
     * re-enumerates in GIP mode, which the attach receiver picks up.
     */
    private void greetXbox360(UsbDevice d, UsbInterface intf) {
        UsbDeviceConnection conn = usb.openDevice(d);
        if (conn == null) {
            setStatus("could not open the receiver");
            return;
        }
        try {
            if (!conn.claimInterface(intf, true)) {
                setStatus("could not claim the receiver's Xbox 360 interface");
                return;
            }
            byte[] reply = new byte[20];
            int got = conn.controlTransfer(
                    UsbConstants.USB_DIR_IN | UsbConstants.USB_TYPE_VENDOR | 0x01 /* recipient: interface */,
                    0x01, 0x0100, 0, reply, reply.length, 100);
            int led = -1;
            for (int e = 0; e < intf.getEndpointCount(); e++) {
                UsbEndpoint ep = intf.getEndpoint(e);
                if (ep.getType() == UsbConstants.USB_ENDPOINT_XFER_INT
                        && ep.getDirection() == UsbConstants.USB_DIR_OUT) {
                    // 01 03 02: LED pattern "player 1".
                    led = conn.bulkTransfer(ep, new byte[] {0x01, 0x03, 0x02}, 3, 100);
                }
            }
            conn.releaseInterface(intf);
            setStatus("greeted receiver in Xbox 360 mode (control " + got + ", led " + led
                    + "); waiting for it to switch to GIP");
        } finally {
            conn.close();
        }
    }

    private boolean askPermission(UsbDevice d) {
        if (usb.hasPermission(d)) {
            return true;
        }
        setStatus("asking for USB permission");
        int flags = Build.VERSION.SDK_INT >= 31 ? PendingIntent.FLAG_MUTABLE : 0;
        Intent i = new Intent(ACTION_PERMISSION).setPackage(getPackageName());
        usb.requestPermission(d, PendingIntent.getBroadcast(this, 0, i, flags));
        return false;
    }

    private void startSession() {
        if (session != 0) {
            return;
        }
        String token = prefs().getString("token", null);
        if (token == null) {
            setStatus("waiting for the helper token (run droidgipbridge.sh ensure over adb)");
            return;
        }
        UsbDevice found = null;
        UsbInterface intf = null;
        for (UsbDevice d : usb.getDeviceList().values()) {
            intf = gipInterface(d);
            if (intf != null) {
                found = d;
                break;
            }
        }
        if (found == null) {
            for (UsbDevice d : usb.getDeviceList().values()) {
                UsbInterface x360 = xbox360Interface(d);
                if (x360 == null) {
                    continue;
                }
                if (d.getDeviceName().equals(greeted)) {
                    return; // greeted already, waiting for re-enumeration
                }
                if (askPermission(d)) {
                    greeted = d.getDeviceName();
                    greetXbox360(d, x360);
                }
                return;
            }
            setStatus("no GIP controller connected");
            return;
        }
        if (!askPermission(found)) {
            return;
        }

        UsbEndpoint in = null;
        UsbEndpoint out = null;
        for (int e = 0; e < intf.getEndpointCount(); e++) {
            UsbEndpoint ep = intf.getEndpoint(e);
            if (ep.getType() != UsbConstants.USB_ENDPOINT_XFER_INT) {
                continue;
            }
            if (ep.getDirection() == UsbConstants.USB_DIR_IN) {
                in = ep;
            } else {
                out = ep;
            }
        }
        if (in == null || out == null) {
            setStatus("GIP interface without interrupt endpoints");
            return;
        }

        UsbDeviceConnection conn = usb.openDevice(found);
        if (conn == null) {
            setStatus("could not open the controller");
            return;
        }
        if (!conn.claimInterface(intf, true)) {
            conn.close();
            setStatus("could not claim the controller's interface");
            return;
        }
        long handle = Bridge.nativeStart(conn.getFileDescriptor(), in.getAddress(), out.getAddress(),
                prefs().getInt("port", DEFAULT_PORT), token);
        if (handle == 0) {
            conn.releaseInterface(intf);
            conn.close();
            setStatus("native session failed to start");
            return;
        }
        device = found;
        connection = conn;
        claimed = intf;
        session = handle;
        setStatus("bridging " + found.getProductName() + String.format(
                " (%04x:%04x)", found.getVendorId(), found.getProductId()));
    }

    private void stopSession(String why) {
        if (session != 0) {
            Bridge.nativeStop(session);
            session = 0;
        }
        if (connection != null) {
            if (claimed != null) {
                connection.releaseInterface(claimed);
            }
            connection.close();
        }
        connection = null;
        claimed = null;
        device = null;
        setStatus(why);
    }

    @Override
    public void onDestroy() {
        unregisterReceiver(receiver);
        stopSession("stopped");
        super.onDestroy();
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
