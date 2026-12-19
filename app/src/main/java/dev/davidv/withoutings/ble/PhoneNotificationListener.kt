package dev.davidv.withoutings.ble

import android.app.Notification
import android.service.notification.NotificationListenerService
import android.service.notification.StatusBarNotification
import android.util.Log
import androidx.core.app.NotificationCompat
import dev.davidv.withoutings.Settings
import dev.davidv.withoutings.WatchRepository
import java.time.DayOfWeek
import java.time.Instant
import java.time.ZoneId
import uniffi.wpp_ffi.Mirrored
import uniffi.wpp_ffi.NotificationCategory
import uniffi.wpp_ffi.PhoneNotification
import uniffi.wpp_ffi.Weekday

/**
 * Hands every notification the phone shows to the rules, which decide what
 * reaches the watch. Bound by the system once the wearer grants notification
 * access, and independent of the connection service's lifetime.
 */
class PhoneNotificationListener : NotificationListenerService() {

    override fun onNotificationPosted(sbn: StatusBarNotification) {
        if (!Settings(this).notifications) return
        val read = read(sbn) ?: return
        WatchRepository.sawSender(read.app, read.sender)
        val service = WatchRepository.get() ?: return
        val outcome = runCatching { service.mirrorPhoneNotification(read) }
            .onFailure { Log.w(TAG, "${sbn.packageName}: not mirrored", it) }
            .getOrNull() ?: return
        if (outcome != Mirrored.FILTERED) Log.i(TAG, "${sbn.packageName}: $outcome")
    }

    override fun onNotificationRemoved(sbn: StatusBarNotification) {
        WatchRepository.get()?.withdrawPhoneNotification(sbn.key)
    }

    private fun read(sbn: StatusBarNotification): PhoneNotification? {
        if (sbn.packageName == packageName) return null
        if (sbn.isOngoing) return null
        val notification = sbn.notification
        // A bundle's summary repeats its children, which arrive on their own.
        if (notification.flags and Notification.FLAG_GROUP_SUMMARY != 0) return null

        val content = conversation(notification) ?: plain(notification) ?: return null
        val local = Instant.ofEpochMilli(sbn.postTime).atZone(ZoneId.systemDefault())
        return PhoneNotification(
            key = sbn.key,
            app = sbn.packageName,
            sender = content.sender,
            title = content.title,
            message = content.message,
            category = category(notification.category),
            weekday = weekday(local.dayOfWeek),
            minuteOfDay = (local.hour * 60 + local.minute).toUShort(),
        )
    }

    private data class Content(val sender: String?, val title: String, val message: String)

    /**
     * Chat apps keep one notification per conversation and append to it, so
     * the newest message and its own author are what is new. The wearer's own
     * reply also lands here when sent from the shade, and is not news to them.
     */
    private fun conversation(notification: Notification): Content? {
        val style = NotificationCompat.MessagingStyle
            .extractMessagingStyleFromNotification(notification) ?: return null
        val last = style.messages.lastOrNull() ?: return null
        val author = last.person ?: return null
        if (author.key != null && author.key == style.user.key) return null
        val sender = author.name?.toString()?.trim()?.takeIf { it.isNotEmpty() } ?: return null
        val text = last.text?.toString()?.trim().orEmpty()
        val group = style.conversationTitle?.toString()?.trim()?.takeIf { style.isGroupConversation }
        val title = if (group.isNullOrEmpty()) sender else "$sender · $group"
        return Content(sender, title, text)
    }

    private fun plain(notification: Notification): Content? {
        val extras = notification.extras
        val title = extras.getCharSequence(Notification.EXTRA_TITLE)?.toString()?.trim().orEmpty()
        val message = (
            extras.getCharSequence(Notification.EXTRA_BIG_TEXT)
                ?: extras.getCharSequence(Notification.EXTRA_TEXT)
            )?.toString()?.trim().orEmpty()
        if (title.isEmpty() && message.isEmpty()) return null
        return Content(title.takeIf { it.isNotEmpty() }, title, message)
    }

    private fun category(category: String?): NotificationCategory = when (category) {
        Notification.CATEGORY_CALL -> NotificationCategory.INCOMING_CALL
        Notification.CATEGORY_MISSED_CALL -> NotificationCategory.MISSED_CALL
        Notification.CATEGORY_MESSAGE, Notification.CATEGORY_SOCIAL -> NotificationCategory.SOCIAL
        Notification.CATEGORY_EMAIL -> NotificationCategory.EMAIL
        Notification.CATEGORY_EVENT, Notification.CATEGORY_REMINDER, Notification.CATEGORY_ALARM ->
            NotificationCategory.SCHEDULE
        Notification.CATEGORY_NAVIGATION -> NotificationCategory.LOCATION
        Notification.CATEGORY_WORKOUT -> NotificationCategory.HEALTH_AND_FITNESS
        else -> NotificationCategory.OTHER
    }

    private fun weekday(day: DayOfWeek): Weekday = when (day) {
        DayOfWeek.MONDAY -> Weekday.MONDAY
        DayOfWeek.TUESDAY -> Weekday.TUESDAY
        DayOfWeek.WEDNESDAY -> Weekday.WEDNESDAY
        DayOfWeek.THURSDAY -> Weekday.THURSDAY
        DayOfWeek.FRIDAY -> Weekday.FRIDAY
        DayOfWeek.SATURDAY -> Weekday.SATURDAY
        DayOfWeek.SUNDAY -> Weekday.SUNDAY
    }

    private companion object {
        const val TAG = "PhoneNotifications"
    }
}
