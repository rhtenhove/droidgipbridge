package nl.rhtenhove.droidgipbridge;

/** The Rust side (crates/bridge). Methods are bound in its JNI_OnLoad. */
final class Bridge {
    static {
        System.loadLibrary("droidgipbridge");
    }

    private Bridge() {}

    /**
     * Start a session on an opened USB device whose GIP interface is claimed.
     * The caller keeps ownership of {@code fd}. Returns a handle for
     * {@link #nativeStop}, or 0 on failure.
     */
    static native long nativeStart(int fd, int epIn, int epOut, int port, String token);

    /** Stop the session and wait for its thread. */
    static native void nativeStop(long handle);

    /** Play a sine tone into the controller's headset jack. */
    static native boolean nativeTone(long handle, int freq, int ms);

    /** Set the controller's GIP power mode (0x04 is off). */
    static native boolean nativePower(long handle, int mode);
}
