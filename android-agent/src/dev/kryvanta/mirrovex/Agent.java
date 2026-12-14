package dev.kryvanta.mirrovex;

import android.hardware.display.DisplayManager;
import android.hardware.display.VirtualDisplay;
import android.hardware.input.InputManager;
import android.media.MediaCodec;
import android.media.MediaCodecInfo;
import android.media.MediaFormat;
import android.net.LocalServerSocket;
import android.net.LocalSocket;
import android.os.Build;
import android.os.IBinder;
import android.os.Looper;
import android.os.SystemClock;
import android.view.Display;
import android.view.InputDevice;
import android.view.InputEvent;
import android.view.KeyCharacterMap;
import android.view.KeyEvent;
import android.view.MotionEvent;
import android.view.Surface;

import java.io.BufferedInputStream;
import java.io.BufferedOutputStream;
import java.io.DataInputStream;
import java.io.DataOutputStream;
import java.io.EOFException;
import java.io.IOException;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.nio.ByteBuffer;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

public final class Agent {
    private static final int MSG_VIDEO_CONFIG = 1;
    private static final int MSG_VIDEO_DATA = 2;

    private static final int CMD_TOUCH_FRAME = 1;
    private static final int CMD_KEY_EVENT = 2;

    private static final int DISPLAY_TYPE_INTERNAL = 1;
    private static final int DISPLAY_STATE_ON = 2;

    private final String socketName;
    private final int maxSize;
    private final int bitRate;
    private final int frameRate;

    private volatile boolean running = true;
    private volatile LocalSocket activeControlSocket;

    private final Object videoWriteLock = new Object();
    private DataOutputStream videoOut;

    private final Object captureLock = new Object();
    private volatile MediaCodec codec;
    private Surface encoderSurface;
    private VirtualDisplay virtualDisplay;
    private IBinder legacyDisplayToken;
    private Thread encodeThread;

    private volatile DisplaySpec activeDisplay = new DisplaySpec(0, 1080, 1920, 0, 0);

    // Input state (accessed from control thread and cleaned up on shutdown)
    private static final int MAX_POINTERS = 16;
    private final LinkedHashMap<Integer, float[]> activePointers = new LinkedHashMap<>();
    private final List<TouchInput> touchFrameScratch = new ArrayList<>(MAX_POINTERS);
    private final LinkedHashMap<Integer, TouchInput> incomingScratch = new LinkedHashMap<>();
    private final List<Integer> releaseScratch = new ArrayList<>(MAX_POINTERS);
    private MotionEvent.PointerProperties[] propsScratch = new MotionEvent.PointerProperties[MAX_POINTERS];
    private MotionEvent.PointerCoords[] coordsScratch = new MotionEvent.PointerCoords[MAX_POINTERS];
    private long touchDownTime = 0;

    private Object inputManagerObj;
    private Method injectInputMethod;
    private Method setDisplayIdMethod;

    private Object displayManagerGlobal;
    private Method getDisplayIdsMethod;
    private Method getDisplayInfoMethod;

    private Class<?> cachedDisplayInfoClass;
    private Field fieldType;
    private Field fieldState;
    private Field fieldLogicalWidth;
    private Field fieldLogicalHeight;
    private Field fieldRotation;
    private Field fieldLayerStack;

    private static final class DisplaySpec {
        final int displayId;
        final int logicalWidth;
        final int logicalHeight;
        final int rotation;
        final int layerStack;

        DisplaySpec(int displayId, int logicalWidth, int logicalHeight, int rotation, int layerStack) {
            this.displayId = displayId;
            this.logicalWidth = logicalWidth;
            this.logicalHeight = logicalHeight;
            this.rotation = rotation;
            this.layerStack = layerStack;
        }

        boolean sameGeometry(DisplaySpec other) {
            return other != null
                    && this.displayId == other.displayId
                    && this.logicalWidth == other.logicalWidth
                    && this.logicalHeight == other.logicalHeight
                    && this.rotation == other.rotation;
        }
    }

    private Agent(String socketName, int maxSize, int bitRate, int frameRate) {
        this.socketName = socketName;
        this.maxSize = maxSize;
        this.bitRate = bitRate;
        this.frameRate = frameRate;
        for (int i = 0; i < MAX_POINTERS; i++) {
            MotionEvent.PointerProperties p = new MotionEvent.PointerProperties();
            p.toolType = MotionEvent.TOOL_TYPE_FINGER;
            propsScratch[i] = p;
            MotionEvent.PointerCoords c = new MotionEvent.PointerCoords();
            c.size = 1.0f;
            coordsScratch[i] = c;
        }
    }

    public static void main(String[] args) {
        if (args.length < 4) {
            System.err.println("usage: Agent <socketName> <maxSize> <bitRate> <fps>");
            System.exit(2);
        }
        String socketName = args[0];
        int maxSize = Integer.parseInt(args[1]);
        int bitRate = Integer.parseInt(args[2]);
        int fps = Integer.parseInt(args[3]);

        if (Looper.getMainLooper() == null) {
            Looper.prepareMainLooper();
        }

        Agent agent = new Agent(socketName, maxSize, bitRate, fps);
        try {
            agent.run();
        } catch (Throwable t) {
            System.err.println("mirrovex-agent fatal: " + t);
            t.printStackTrace(System.err);
            System.exit(1);
        }
        System.exit(0);
    }

    private void initReflection() throws Exception {
        Class<?> dmgClass = Class.forName("android.hardware.display.DisplayManagerGlobal");
        displayManagerGlobal = dmgClass.getMethod("getInstance").invoke(null);
        getDisplayIdsMethod = dmgClass.getMethod("getDisplayIds");
        getDisplayInfoMethod = dmgClass.getMethod("getDisplayInfo", int.class);

        try {
            Class<?> imgClass = Class.forName("android.hardware.input.InputManagerGlobal");
            inputManagerObj = imgClass.getMethod("getInstance").invoke(null);
        } catch (Throwable ignored) {
            inputManagerObj = InputManager.class.getMethod("getInstance").invoke(null);
        }
        injectInputMethod = inputManagerObj.getClass().getMethod("injectInputEvent", InputEvent.class, int.class);
        setDisplayIdMethod = InputEvent.class.getMethod("setDisplayId", int.class);
    }

    private void run() throws Exception {
        initReflection();

        try (LocalServerSocket server = new LocalServerSocket(socketName)) {
            System.out.println("MIRROVEX_LISTENING");
            System.out.flush();
            try (LocalSocket videoSocket = server.accept();
                 LocalSocket controlSocket = server.accept()) {
                activeControlSocket = controlSocket;
                videoSocket.setSendBufferSize(512 * 1024);
                videoOut = new DataOutputStream(new BufferedOutputStream(videoSocket.getOutputStream(), 65536));
                DataInputStream controlIn = new DataInputStream(new BufferedInputStream(controlSocket.getInputStream()));

                DisplaySpec initial = findActiveInternalDisplay();
                activeDisplay = initial;
                startCapture(initial);

                Thread monitorThread = new Thread(this::monitorDisplayLoop, "mv-display-monitor");
                monitorThread.setDaemon(true);
                monitorThread.start();

                readControlLoop(controlIn);
            } finally {
                running = false;
                activeControlSocket = null;
                cancelAllPointers();
                stopCapture();
            }
        }
    }

    private DisplaySpec findActiveInternalDisplay() {
        DisplaySpec fallback = activeDisplay;
        try {
            int[] ids = (int[]) getDisplayIdsMethod.invoke(displayManagerGlobal);
            if (ids == null || ids.length == 0) {
                return fallback;
            }
            DisplaySpec firstInternal = null;
            for (int id : ids) {
                Object info = getDisplayInfoMethod.invoke(displayManagerGlobal, id);
                if (info == null) {
                    continue;
                }
                int type = readDisplayInt(info, 0, -1);
                int state = readDisplayInt(info, 1, Display.STATE_UNKNOWN);
                int w = readDisplayInt(info, 2, 0);
                int h = readDisplayInt(info, 3, 0);
                int rot = readDisplayInt(info, 4, 0);
                int layerStack = readDisplayInt(info, 5, 0);
                if (w <= 0 || h <= 0) {
                    continue;
                }
                DisplaySpec spec = new DisplaySpec(id, w, h, rot, layerStack);
                if (type == DISPLAY_TYPE_INTERNAL) {
                    if (firstInternal == null) {
                        firstInternal = spec;
                    }
                    if (state == DISPLAY_STATE_ON) {
                        return spec;
                    }
                }
                if (id == 0 && firstInternal == null) {
                    firstInternal = spec;
                }
            }
            if (firstInternal != null) {
                return firstInternal;
            }
        } catch (Throwable t) {
            System.err.println("mirrovex-agent display query error: " + t);
        }
        return fallback;
    }

    private int readDisplayInt(Object target, int slot, int defVal) {
        Class<?> cls = target.getClass();
        if (cachedDisplayInfoClass != cls) {
            cachedDisplayInfoClass = cls;
            fieldType = findField(cls, "type");
            fieldState = findField(cls, "state");
            fieldLogicalWidth = findField(cls, "logicalWidth");
            fieldLogicalHeight = findField(cls, "logicalHeight");
            fieldRotation = findField(cls, "rotation");
            fieldLayerStack = findField(cls, "layerStack");
        }
        Field f;
        switch (slot) {
            case 0:
                f = fieldType;
                break;
            case 1:
                f = fieldState;
                break;
            case 2:
                f = fieldLogicalWidth;
                break;
            case 3:
                f = fieldLogicalHeight;
                break;
            case 4:
                f = fieldRotation;
                break;
            case 5:
                f = fieldLayerStack;
                break;
            default:
                f = null;
                break;
        }
        if (f == null) {
            return defVal;
        }
        try {
            return f.getInt(target);
        } catch (Throwable ignored) {
            return defVal;
        }
    }

    private static Field findField(Class<?> cls, String name) {
        try {
            return cls.getField(name);
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static int[] computeEncodedSize(int logicalW, int logicalH, int maxSize) {
        int w = logicalW;
        int h = logicalH;
        if (maxSize > 0 && Math.max(w, h) > maxSize) {
            if (w >= h) {
                h = (int) Math.round((double) h * maxSize / w);
                w = maxSize;
            } else {
                w = (int) Math.round((double) w * maxSize / h);
                h = maxSize;
            }
        }
        w = Math.max(16, (w / 16) * 16);
        h = Math.max(16, (h / 16) * 16);
        return new int[]{w, h};
    }

    private void startCapture(DisplaySpec spec) throws Exception {
        synchronized (captureLock) {
            activeDisplay = spec;
            int[] enc = computeEncodedSize(spec.logicalWidth, spec.logicalHeight, maxSize);
            int encW = enc[0];
            int encH = enc[1];

            MediaCodec mc = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_VIDEO_AVC);
            Surface surface = null;
            try {
                try {
                    mc.configure(createVideoFormat(encW, encH, true), null, null, MediaCodec.CONFIGURE_FLAG_ENCODE);
                } catch (Exception e) {
                    mc.reset();
                    mc.configure(createVideoFormat(encW, encH, false), null, null, MediaCodec.CONFIGURE_FLAG_ENCODE);
                }
                surface = mc.createInputSurface();
                createMirrorSurface(spec, encW, encH, surface);
                sendVideoConfig(spec.logicalWidth, spec.logicalHeight, encW, encH, spec.rotation);
                mc.start();
            } catch (Throwable t) {
                if (virtualDisplay != null) {
                    try {
                        virtualDisplay.release();
                    } catch (Throwable ignored) {
                    }
                    virtualDisplay = null;
                }
                if (legacyDisplayToken != null) {
                    destroyLegacyDisplay(legacyDisplayToken);
                    legacyDisplayToken = null;
                }
                if (surface != null) {
                    try {
                        surface.release();
                    } catch (Throwable ignored) {
                    }
                }
                try {
                    mc.release();
                } catch (Throwable ignored) {
                }
                throw t;
            }
            codec = mc;
            encoderSurface = surface;

            final MediaCodec loopCodec = mc;
            Thread t = new Thread(() -> encodeLoop(loopCodec), "mv-h264-enc");
            t.setDaemon(true);
            t.start();
            encodeThread = t;
        }
    }

    private void stopCapture() {
        MediaCodec mc;
        Surface surf;
        VirtualDisplay vd;
        IBinder token;
        Thread t;
        synchronized (captureLock) {
            mc = codec;
            surf = encoderSurface;
            vd = virtualDisplay;
            token = legacyDisplayToken;
            t = encodeThread;
            codec = null;
            encoderSurface = null;
            virtualDisplay = null;
            legacyDisplayToken = null;
            encodeThread = null;
        }
        if (mc != null) {
            try {
                mc.signalEndOfInputStream();
            } catch (Throwable ignored) {
            }
            try {
                mc.stop();
            } catch (Throwable ignored) {
            }
        }
        if (t != null && t != Thread.currentThread()) {
            try {
                t.join(1000);
            } catch (InterruptedException ignored) {
            }
        }
        if (vd != null) {
            try {
                vd.release();
            } catch (Throwable ignored) {
            }
        }
        if (token != null) {
            destroyLegacyDisplay(token);
        }
        if (mc != null) {
            try {
                mc.release();
            } catch (Throwable ignored) {
            }
        }
        if (surf != null) {
            try {
                surf.release();
            } catch (Throwable ignored) {
            }
        }
    }

    private MediaFormat createVideoFormat(int w, int h, boolean withProfile) {
        MediaFormat format = MediaFormat.createVideoFormat(MediaFormat.MIMETYPE_VIDEO_AVC, w, h);
        format.setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface);
        format.setInteger(MediaFormat.KEY_BIT_RATE, bitRate);
        format.setInteger(MediaFormat.KEY_FRAME_RATE, frameRate);
        format.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2);
        format.setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 100_000L);
        if (withProfile) {
            format.setInteger(MediaFormat.KEY_PROFILE, MediaCodecInfo.CodecProfileLevel.AVCProfileBaseline);
            format.setInteger(MediaFormat.KEY_LEVEL, MediaCodecInfo.CodecProfileLevel.AVCLevel41);
            if (Build.VERSION.SDK_INT >= 30) {
                format.setInteger(MediaFormat.KEY_LOW_LATENCY, 1);
            }
        }
        return format;
    }

    private void createMirrorSurface(DisplaySpec spec, int encW, int encH, Surface surface) throws Exception {
        if (Build.VERSION.SDK_INT >= 34) {
            try {
                Method m = DisplayManager.class.getMethod(
                        "createVirtualDisplay",
                        String.class,
                        int.class,
                        int.class,
                        int.class,
                        Surface.class
                );
                VirtualDisplay vd = (VirtualDisplay) m.invoke(null, "Mirrovex", encW, encH, spec.displayId, surface);
                if (vd != null) {
                    virtualDisplay = vd;
                    return;
                }
            } catch (Throwable t) {
                System.err.println("mirrovex-agent DisplayManager.createVirtualDisplay failed, trying SurfaceControl: " + t);
            }
        }
        legacyDisplayToken = createLegacyMirrorDisplay(spec, encW, encH, surface);
    }

    private static IBinder createLegacyMirrorDisplay(DisplaySpec spec, int encW, int encH, Surface surface) throws Exception {
        Class<?> scClass = Class.forName("android.view.SurfaceControl");
        Method createDisplay = scClass.getMethod("createDisplay", String.class, boolean.class);
        IBinder token = (IBinder) createDisplay.invoke(null, "Mirrovex", false);

        Method openTx = scClass.getMethod("openTransaction");
        Method closeTx = scClass.getMethod("closeTransaction");
        Method setSurface = scClass.getMethod("setDisplaySurface", IBinder.class, Surface.class);
        Method setProj = scClass.getMethod(
                "setDisplayProjection",
                IBinder.class,
                int.class,
                android.graphics.Rect.class,
                android.graphics.Rect.class
        );
        Method setLayerStack = scClass.getMethod("setDisplayLayerStack", IBinder.class, int.class);

        openTx.invoke(null);
        try {
            setSurface.invoke(null, token, surface);
            setProj.invoke(
                    null,
                    token,
                    0,
                    new android.graphics.Rect(0, 0, spec.logicalWidth, spec.logicalHeight),
                    new android.graphics.Rect(0, 0, encW, encH)
            );
            setLayerStack.invoke(null, token, spec.layerStack);
        } finally {
            closeTx.invoke(null);
        }
        return token;
    }

    private static void destroyLegacyDisplay(IBinder token) {
        try {
            Class<?> scClass = Class.forName("android.view.SurfaceControl");
            Method destroyDisplay = scClass.getMethod("destroyDisplay", IBinder.class);
            destroyDisplay.invoke(null, token);
        } catch (Throwable ignored) {
        }
    }

    private void abortSession() {
        running = false;
        LocalSocket ctrl = activeControlSocket;
        if (ctrl != null) {
            try {
                ctrl.shutdownInput();
            } catch (Throwable ignored) {
            }
            try {
                ctrl.close();
            } catch (Throwable ignored) {
            }
        }
    }

    private void encodeLoop(MediaCodec mc) {
        MediaCodec.BufferInfo info = new MediaCodec.BufferInfo();
        byte[] codecConfig = null;
        byte[] scratch = new byte[0];
        boolean unexpectedExit = false;
        while (running && codec == mc) {
            int idx;
            try {
                idx = mc.dequeueOutputBuffer(info, 100_000);
            } catch (Throwable t) {
                if (running && codec == mc) {
                    unexpectedExit = true;
                }
                break;
            }
            if (idx < 0) {
                continue;
            }
            try {
                ByteBuffer buf = mc.getOutputBuffer(idx);
                if (buf != null && info.size > 0) {
                    boolean isConfig = (info.flags & MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0;
                    boolean isKey = (info.flags & MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0;
                    buf.position(info.offset);
                    if (isConfig) {
                        codecConfig = new byte[info.size];
                        buf.get(codecConfig);
                        sendVideoFrame(MSG_VIDEO_DATA, codecConfig, codecConfig.length);
                    } else if (isKey && codecConfig != null) {
                        int total = codecConfig.length + info.size;
                        if (scratch.length < total) {
                            scratch = new byte[total];
                        }
                        System.arraycopy(codecConfig, 0, scratch, 0, codecConfig.length);
                        buf.get(scratch, codecConfig.length, info.size);
                        sendVideoFrame(MSG_VIDEO_DATA, scratch, total);
                    } else {
                        if (scratch.length < info.size) {
                            scratch = new byte[info.size];
                        }
                        buf.get(scratch, 0, info.size);
                        sendVideoFrame(MSG_VIDEO_DATA, scratch, info.size);
                    }
                }
            } catch (IOException e) {
                unexpectedExit = true;
                break;
            } finally {
                try {
                    mc.releaseOutputBuffer(idx, false);
                } catch (Throwable ignored) {
                }
            }
            if ((info.flags & MediaCodec.BUFFER_FLAG_END_OF_STREAM) != 0) {
                if (running && codec == mc) {
                    unexpectedExit = true;
                }
                break;
            }
        }
        if (unexpectedExit) {
            abortSession();
        }
    }

    private void monitorDisplayLoop() {
        while (running) {
            try {
                Thread.sleep(250);
            } catch (InterruptedException ignored) {
                return;
            }
            if (!running) {
                return;
            }
            DisplaySpec current = findActiveInternalDisplay();
            if (!current.sameGeometry(activeDisplay)) {
                System.err.println("mirrovex-agent display changed -> id=" + current.displayId
                        + " " + current.logicalWidth + "x" + current.logicalHeight
                        + " rot=" + current.rotation);
                try {
                    stopCapture();
                    startCapture(current);
                } catch (Throwable t) {
                    System.err.println("mirrovex-agent restart capture failed: " + t);
                    abortSession();
                    return;
                }
            }
        }
    }

    private void sendVideoConfig(int logicalW, int logicalH, int encW, int encH, int rotation) throws IOException {
        ByteBuffer payload = ByteBuffer.allocate(17);
        payload.putInt(logicalW);
        payload.putInt(logicalH);
        payload.putInt(encW);
        payload.putInt(encH);
        payload.put((byte) (rotation & 0xFF));
        byte[] raw = payload.array();
        sendVideoFrame(MSG_VIDEO_CONFIG, raw, raw.length);
    }

    private void sendVideoFrame(int type, byte[] payload, int length) throws IOException {
        synchronized (videoWriteLock) {
            if (videoOut == null) {
                return;
            }
            videoOut.writeByte(type);
            videoOut.writeInt(length);
            videoOut.write(payload, 0, length);
            videoOut.flush();
        }
    }

    private void readControlLoop(DataInputStream in) {
        while (running) {
            int cmd;
            try {
                cmd = in.readUnsignedByte();
                if (cmd == CMD_TOUCH_FRAME) {
                    int count = in.readUnsignedByte();
                    touchFrameScratch.clear();
                    DisplaySpec spec = activeDisplay;
                    float maxX = Math.max(1, spec.logicalWidth - 1);
                    float maxY = Math.max(1, spec.logicalHeight - 1);
                    for (int i = 0; i < count; i++) {
                        int id = in.readUnsignedByte();
                        boolean touching = in.readUnsignedByte() != 0;
                        int rawX = in.readUnsignedShort();
                        int rawY = in.readUnsignedShort();
                        float px = (rawX / 65535.0f) * maxX;
                        float py = (rawY / 65535.0f) * maxY;
                        touchFrameScratch.add(new TouchInput(id, touching, px, py));
                    }
                    handleTouchFrame(touchFrameScratch, spec.displayId);
                } else if (cmd == CMD_KEY_EVENT) {
                    int keyCode = in.readInt();
                    injectKey(activeDisplay.displayId, keyCode);
                } else {
                    System.err.println("mirrovex-agent unknown command: " + cmd);
                    break;
                }
            } catch (EOFException eof) {
                break;
            } catch (IOException e) {
                break;
            } catch (Throwable t) {
                System.err.println("mirrovex-agent control error: " + t);
            }
        }
    }

    private static final class TouchInput {
        final int id;
        final boolean touching;
        final float x;
        final float y;

        TouchInput(int id, boolean touching, float x, float y) {
            this.id = id;
            this.touching = touching;
            this.x = x;
            this.y = y;
        }
    }

    private void handleTouchFrame(List<TouchInput> frame, int displayId) {
        long now = SystemClock.uptimeMillis();
        incomingScratch.clear();
        for (TouchInput t : frame) {
            incomingScratch.put(t.id, t);
        }

        // 1. Newly pressed pointers
        for (TouchInput t : frame) {
            if (t.touching && !activePointers.containsKey(t.id)) {
                activePointers.put(t.id, new float[]{t.x, t.y});
                if (activePointers.size() == 1) {
                    touchDownTime = now;
                    injectMotion(displayId, MotionEvent.ACTION_DOWN, now);
                } else {
                    int index = indexOfPointer(t.id);
                    int action = MotionEvent.ACTION_POINTER_DOWN | (index << MotionEvent.ACTION_POINTER_INDEX_SHIFT);
                    injectMotion(displayId, action, now);
                }
            }
        }

        // 2. Moved pointers
        boolean moved = false;
        for (TouchInput t : frame) {
            if (t.touching) {
                float[] cur = activePointers.get(t.id);
                if (cur != null && (Math.abs(cur[0] - t.x) > 0.01f || Math.abs(cur[1] - t.y) > 0.01f)) {
                    cur[0] = t.x;
                    cur[1] = t.y;
                    moved = true;
                }
            }
        }
        if (moved && !activePointers.isEmpty()) {
            injectMotion(displayId, MotionEvent.ACTION_MOVE, now);
        }

        // 3. Released pointers (explicitly touching == false or omitted from frame)
        releaseScratch.clear();
        for (Map.Entry<Integer, float[]> entry : activePointers.entrySet()) {
            int id = entry.getKey();
            TouchInput t = incomingScratch.get(id);
            if (t == null) {
                releaseScratch.add(id);
            } else if (!t.touching) {
                entry.getValue()[0] = t.x;
                entry.getValue()[1] = t.y;
                releaseScratch.add(id);
            }
        }
        for (int id : releaseScratch) {
            if (!activePointers.containsKey(id)) {
                continue;
            }
            if (activePointers.size() == 1) {
                injectMotion(displayId, MotionEvent.ACTION_UP, now);
                activePointers.remove(id);
                touchDownTime = 0;
            } else {
                int index = indexOfPointer(id);
                int action = MotionEvent.ACTION_POINTER_UP | (index << MotionEvent.ACTION_POINTER_INDEX_SHIFT);
                injectMotion(displayId, action, now);
                activePointers.remove(id);
            }
        }
    }

    private void cancelAllPointers() {
        if (activePointers.isEmpty()) {
            return;
        }
        long now = SystemClock.uptimeMillis();
        injectMotion(activeDisplay.displayId, MotionEvent.ACTION_CANCEL, now);
        activePointers.clear();
        touchDownTime = 0;
    }

    private int indexOfPointer(int id) {
        int idx = 0;
        for (Integer key : activePointers.keySet()) {
            if (key == id) {
                return idx;
            }
            idx++;
        }
        return 0;
    }

    private void ensurePointerScratch(int count) {
        if (propsScratch.length >= count) {
            return;
        }
        MotionEvent.PointerProperties[] newProps = new MotionEvent.PointerProperties[count];
        MotionEvent.PointerCoords[] newCoords = new MotionEvent.PointerCoords[count];
        System.arraycopy(propsScratch, 0, newProps, 0, propsScratch.length);
        System.arraycopy(coordsScratch, 0, newCoords, 0, coordsScratch.length);
        for (int i = propsScratch.length; i < count; i++) {
            MotionEvent.PointerProperties p = new MotionEvent.PointerProperties();
            p.toolType = MotionEvent.TOOL_TYPE_FINGER;
            newProps[i] = p;
            MotionEvent.PointerCoords c = new MotionEvent.PointerCoords();
            c.size = 1.0f;
            newCoords[i] = c;
        }
        propsScratch = newProps;
        coordsScratch = newCoords;
    }

    private void injectMotion(int displayId, int action, long eventTime) {
        int count = activePointers.size();
        if (count == 0) {
            return;
        }
        ensurePointerScratch(count);
        float pressure = (action == MotionEvent.ACTION_UP || action == MotionEvent.ACTION_CANCEL) ? 0.0f : 1.0f;
        int i = 0;
        for (Map.Entry<Integer, float[]> entry : activePointers.entrySet()) {
            MotionEvent.PointerProperties p = propsScratch[i];
            p.id = entry.getKey();

            MotionEvent.PointerCoords c = coordsScratch[i];
            c.x = entry.getValue()[0];
            c.y = entry.getValue()[1];
            c.pressure = pressure;
            i++;
        }
        long down = touchDownTime > 0 ? touchDownTime : eventTime;
        MotionEvent ev = MotionEvent.obtain(
                down,
                eventTime,
                action,
                count,
                propsScratch,
                coordsScratch,
                0,
                0,
                1.0f,
                1.0f,
                0,
                0,
                InputDevice.SOURCE_TOUCHSCREEN,
                0
        );
        try {
            setDisplayIdMethod.invoke(ev, displayId);
            injectInputMethod.invoke(inputManagerObj, ev, 0);
        } catch (Throwable t) {
            System.err.println("mirrovex-agent injectMotion failed: " + t);
        } finally {
            ev.recycle();
        }
    }

    private void injectKey(int displayId, int keyCode) {
        long now = SystemClock.uptimeMillis();
        for (int action : new int[]{KeyEvent.ACTION_DOWN, KeyEvent.ACTION_UP}) {
            KeyEvent ev = new KeyEvent(
                    now,
                    now,
                    action,
                    keyCode,
                    0,
                    0,
                    KeyCharacterMap.VIRTUAL_KEYBOARD,
                    0,
                    0,
                    InputDevice.SOURCE_KEYBOARD
            );
            try {
                setDisplayIdMethod.invoke(ev, displayId);
                injectInputMethod.invoke(inputManagerObj, ev, 0);
            } catch (Throwable t) {
                System.err.println("mirrovex-agent injectKey failed: " + t);
            }
        }
    }
}
