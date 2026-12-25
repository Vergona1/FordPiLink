package org.fordpilink.location;

import java.util.List;

/**
 * One live element of an app's screen: Android's AccessibilityNodeInfo, or a
 * fake one in the tests. Any call may find that the element is gone.
 */
interface Element {
    String packageName();

    int windowId();

    CharSequence text();

    CharSequence description();

    /** With the package: "com.waze:id/name". May be null. */
    String resourceName();

    CharSequence className();

    boolean visible();

    boolean password();

    boolean clickable();

    boolean enabled();

    boolean checked();

    boolean editable();

    boolean scrollable();

    /** Left, top, right, bottom, px. */
    int[] bounds();

    int childCount();

    /** May be null: the screen can change at any time. */
    Element child(int index);

    /** The elements inside with this resource name, given with the package. */
    List<Element> findById(String resourceName);

    /** The element around this one, or null. */
    Element parent();

    /** Reads the element from the app again; false when it is gone. */
    boolean refresh();

    /** Returns whether the app took it, as the next two do. */
    boolean click();

    boolean setText(String text);

    boolean scrollForward();
}
