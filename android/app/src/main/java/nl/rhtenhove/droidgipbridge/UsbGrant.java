package nl.rhtenhove.droidgipbridge;

import android.hardware.usb.UsbDevice;
import android.os.Bundle;
import android.os.IBinder;

import java.lang.reflect.Method;

/**
 * Grants the app access to the connected controllers it would bridge. Run as
 * the shell user, which holds MANAGE_USB, by the device script:
 *
 * <pre>CLASSPATH=&lt;apk&gt; app_process / nl.rhtenhove.droidgipbridge.UsbGrant</pre>
 *
 * Android remembers "always open with droidgipbridge" per device, but only
 * acts on it when the device is plugged in. After a reboot the receiver is
 * already there, so without this the app would have to ask again.
 */
public final class UsbGrant {
    private static final String PACKAGE = "nl.rhtenhove.droidgipbridge";

    private UsbGrant() {
    }

    public static void main(String[] args) {
        int granted = 0;
        try {
            Object usb = service("usb", "android.hardware.usb.IUsbManager");
            Object pm = service("package", "android.content.pm.IPackageManager");
            int uid = (int) pm.getClass()
                    .getMethod("getPackageUid", String.class, int.class, int.class)
                    .invoke(pm, PACKAGE, 0, 0);
            if (uid < 0) {
                System.err.println("usb grant: " + PACKAGE + " is not installed");
                System.exit(1);
            }
            Bundle devices = new Bundle();
            usb.getClass().getMethod("getDeviceList", Bundle.class).invoke(usb, devices);
            Method grant = usb.getClass()
                    .getMethod("grantDevicePermission", UsbDevice.class, int.class);
            for (String name : devices.keySet()) {
                UsbDevice d = devices.getParcelable(name);
                if (d != null && (BridgeService.gipInterface(d) != null
                        || BridgeService.xbox360Interface(d) != null)) {
                    grant.invoke(usb, d, uid);
                    granted++;
                }
            }
        } catch (Throwable t) {
            System.err.println("usb grant: " + t);
            System.exit(1);
        }
        System.out.println("usb grant: " + granted + " device(s)");
        System.exit(0);
    }

    /** A system service's binder interface, through the hidden ServiceManager. */
    private static Object service(String name, String iface) throws Exception {
        IBinder b = (IBinder) Class.forName("android.os.ServiceManager")
                .getMethod("getService", String.class)
                .invoke(null, name);
        return Class.forName(iface + "$Stub")
                .getMethod("asInterface", IBinder.class)
                .invoke(null, b);
    }
}
