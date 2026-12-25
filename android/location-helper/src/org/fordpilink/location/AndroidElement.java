package org.fordpilink.location;

import android.graphics.Rect;
import android.os.Bundle;
import android.view.accessibility.AccessibilityNodeInfo;
import java.util.ArrayList;
import java.util.List;

/** An element of a real screen. */
final class AndroidElement implements Element {
    private final AccessibilityNodeInfo info;

    private AndroidElement(AccessibilityNodeInfo info) {
        this.info = info;
    }

    static Element of(AccessibilityNodeInfo info) {
        return info == null ? null : new AndroidElement(info);
    }

    @Override
    public String packageName() {
        CharSequence name = info.getPackageName();
        return name == null ? null : name.toString();
    }

    @Override
    public int windowId() {
        return info.getWindowId();
    }

    @Override
    public CharSequence text() {
        return info.getText();
    }

    @Override
    public CharSequence description() {
        return info.getContentDescription();
    }

    @Override
    public String resourceName() {
        return info.getViewIdResourceName();
    }

    @Override
    public CharSequence className() {
        return info.getClassName();
    }

    @Override
    public boolean visible() {
        return info.isVisibleToUser();
    }

    @Override
    public boolean password() {
        return info.isPassword();
    }

    @Override
    public boolean clickable() {
        return info.isClickable();
    }

    @Override
    public boolean enabled() {
        return info.isEnabled();
    }

    /** Lists and tabs mark their choice as selected, switches as checked. */
    @Override
    public boolean checked() {
        return info.isChecked() || info.isSelected();
    }

    @Override
    public boolean editable() {
        return info.isEditable();
    }

    @Override
    public boolean scrollable() {
        return info.isScrollable();
    }

    @Override
    public int[] bounds() {
        Rect r = new Rect();
        info.getBoundsInScreen(r);
        return new int[] {r.left, r.top, r.right, r.bottom};
    }

    @Override
    public int childCount() {
        return info.getChildCount();
    }

    @Override
    public Element child(int index) {
        return of(info.getChild(index));
    }

    @Override
    public List<Element> findById(String resourceName) {
        List<Element> found = new ArrayList<Element>();
        for (AccessibilityNodeInfo one : info.findAccessibilityNodeInfosByViewId(resourceName)) {
            if (one != null) {
                found.add(of(one));
            }
        }
        return found;
    }

    @Override
    public Element parent() {
        return of(info.getParent());
    }

    @Override
    public boolean refresh() {
        return info.refresh();
    }

    @Override
    public boolean click() {
        return info.performAction(AccessibilityNodeInfo.ACTION_CLICK);
    }

    @Override
    public boolean setText(String text) {
        Bundle arguments = new Bundle();
        arguments.putCharSequence(
                AccessibilityNodeInfo.ACTION_ARGUMENT_SET_TEXT_CHARSEQUENCE, text);
        return info.performAction(AccessibilityNodeInfo.ACTION_SET_TEXT, arguments);
    }

    @Override
    public boolean scrollForward() {
        return info.performAction(AccessibilityNodeInfo.ACTION_SCROLL_FORWARD);
    }
}
