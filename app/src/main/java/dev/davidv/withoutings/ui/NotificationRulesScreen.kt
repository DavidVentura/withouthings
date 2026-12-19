package dev.davidv.withoutings.ui

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.provider.Settings as AndroidSettings
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.DeleteOutline
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TimePicker
import androidx.compose.material3.rememberTimePickerState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalLifecycleOwner
import androidx.compose.ui.unit.dp
import androidx.core.app.NotificationManagerCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import dev.davidv.withoutings.ble.PhoneNotificationListener
import dev.davidv.withoutings.ui.theme.AppTheme
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import uniffi.wpp_ffi.NotificationRule
import uniffi.wpp_ffi.NotificationRuleSpec
import uniffi.wpp_ffi.RuleHours
import uniffi.wpp_ffi.RuleSchedule
import uniffi.wpp_ffi.RuleSenders
import uniffi.wpp_ffi.Weekday

private data class AppChoice(val pkg: String, val label: String)

private fun launchableApps(context: Context): List<AppChoice> {
    val pm = context.packageManager
    val launcher = Intent(Intent.ACTION_MAIN).addCategory(Intent.CATEGORY_LAUNCHER)
    return pm.queryIntentActivities(launcher, 0)
        .map { AppChoice(it.activityInfo.packageName, it.loadLabel(pm).toString()) }
        .filter { it.pkg != context.packageName }
        .distinctBy { it.pkg }
        .sortedBy { it.label.lowercase() }
}

private fun appLabel(context: Context, pkg: String): String =
    runCatching {
        val pm = context.packageManager
        pm.getApplicationLabel(pm.getApplicationInfo(pkg, 0)).toString()
    }.getOrDefault(pkg)

@Composable
private fun rememberNotificationAccess(): Boolean {
    val context = LocalContext.current
    val owner = LocalLifecycleOwner.current
    fun granted() = context.packageName in NotificationManagerCompat.getEnabledListenerPackages(context)
    var access by remember { mutableStateOf(granted()) }
    DisposableEffect(owner) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_RESUME) access = granted()
        }
        owner.lifecycle.addObserver(observer)
        onDispose { owner.lifecycle.removeObserver(observer) }
    }
    return access
}

private fun openAccessSettings(context: Context) {
    val component = ComponentName(context, PhoneNotificationListener::class.java)
    context.startActivity(
        Intent(AndroidSettings.ACTION_NOTIFICATION_LISTENER_DETAIL_SETTINGS)
            .putExtra(AndroidSettings.EXTRA_NOTIFICATION_LISTENER_COMPONENT_NAME, component.flattenToString())
    )
}

private val WEEKDAYS = listOf(
    Weekday.MONDAY, Weekday.TUESDAY, Weekday.WEDNESDAY, Weekday.THURSDAY, Weekday.FRIDAY,
)
private val WEEKEND = listOf(Weekday.SATURDAY, Weekday.SUNDAY)

private fun shortName(day: Weekday): String = when (day) {
    Weekday.MONDAY -> "Mon"
    Weekday.TUESDAY -> "Tue"
    Weekday.WEDNESDAY -> "Wed"
    Weekday.THURSDAY -> "Thu"
    Weekday.FRIDAY -> "Fri"
    Weekday.SATURDAY -> "Sat"
    Weekday.SUNDAY -> "Sun"
}

private fun clock(minute: UShort): String = "%02d:%02d".format(minute.toInt() / 60, minute.toInt() % 60)

private fun describe(schedule: RuleSchedule): String = when (schedule) {
    is RuleSchedule.Always -> "any time"
    is RuleSchedule.Weekly -> {
        val days = schedule.days.toSet()
        val dayText = when (days) {
            Weekday.entries.toSet() -> "every day"
            WEEKDAYS.toSet() -> "weekdays"
            WEEKEND.toSet() -> "weekends"
            else -> Weekday.entries.filter { it in days }.joinToString(", ", transform = ::shortName)
        }
        when (val hours = schedule.hours) {
            is RuleHours.AllDay -> dayText
            is RuleHours.Between -> "$dayText ${clock(hours.startMinute)}–${clock(hours.endMinute)}"
        }
    }
}

private fun describe(senders: RuleSenders): String = when (senders) {
    is RuleSenders.Anyone -> "anyone"
    is RuleSenders.Only -> senders.names.joinToString(", ")
}

@Composable
fun NotificationRulesScreen(
    rules: List<NotificationRule>,
    onAdd: () -> Unit,
    onEdit: (Long) -> Unit,
    onDelete: (Long) -> Unit,
    onBack: () -> Unit,
) {
    val context = LocalContext.current
    val access = rememberNotificationAccess()
    var deleting by remember { mutableStateOf<NotificationRule?>(null) }

    DetailScaffold(title = "Notifications on the watch", onBack = onBack) {
        Text(
            "Only notifications a rule lets through reach the watch. With no rules, " +
                "nothing does.",
            style = AppTheme.type.bodyLarge,
            color = AppTheme.colors.onSurfaceTertiary,
        )
        if (!access) {
            SettingRow(
                "Notification access",
                "Needed to read the phone's notifications at all",
            ) {
                OutlineAction("Grant") { openAccessSettings(context) }
            }
        }
        Column(Modifier.weight(1f).verticalScroll(rememberScrollState())) {
            if (rules.isEmpty()) EmptyNote("No rules yet.")
            rules.forEachIndexed { index, rule ->
                if (index > 0) RowDivider(inset = 0.dp)
                Row(
                    Modifier.fillMaxWidth().clickable { onEdit(rule.id) }.padding(vertical = 10.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Column(Modifier.weight(1f)) {
                        Text(appLabel(context, rule.spec.app), style = AppTheme.type.rowTitle)
                        Text(
                            "From ${describe(rule.spec.senders)}, ${describe(rule.spec.schedule)}",
                            style = AppTheme.type.rowMeta,
                            color = AppTheme.colors.onSurfaceTertiary,
                        )
                    }
                    GlyphButton(Icons.Rounded.DeleteOutline, "Delete") { deleting = rule }
                }
            }
        }
        FilledAction("Add a rule", Modifier.fillMaxWidth(), onClick = onAdd)
    }

    val target = deleting ?: return
    AlertDialog(
        onDismissRequest = { deleting = null },
        containerColor = MaterialTheme.colorScheme.surfaceContainer,
        title = { Text("Delete this rule?") },
        text = { Text("${appLabel(context, target.spec.app)} · ${describe(target.spec.senders)}") },
        confirmButton = { TextButton(onClick = { deleting = null; onDelete(target.id) }) { Text("Delete") } },
        dismissButton = { TextButton(onClick = { deleting = null }) { Text("Cancel") } },
    )
}

private enum class SenderMode { Anyone, Only }
private enum class ScheduleMode { Always, Weekly }
private enum class HoursMode { AllDay, Between }
private enum class Bound { Start, End }

@OptIn(ExperimentalLayoutApi::class)
@Composable
fun NotificationRuleScreen(
    existing: NotificationRuleSpec?,
    seenSenders: Map<String, List<String>>,
    onSave: (NotificationRuleSpec) -> Unit,
    onBack: () -> Unit,
) {
    val context = LocalContext.current
    val senders = existing?.senders
    val schedule = existing?.schedule as? RuleSchedule.Weekly
    val window = schedule?.hours as? RuleHours.Between

    var app by remember { mutableStateOf(existing?.app) }
    var senderMode by remember {
        mutableStateOf(if (senders is RuleSenders.Only) SenderMode.Only else SenderMode.Anyone)
    }
    var names by remember { mutableStateOf((senders as? RuleSenders.Only)?.names.orEmpty()) }
    var typed by remember { mutableStateOf("") }
    var scheduleMode by remember {
        mutableStateOf(if (schedule != null) ScheduleMode.Weekly else ScheduleMode.Always)
    }
    var days by remember { mutableStateOf(schedule?.days?.toSet() ?: WEEKDAYS.toSet()) }
    var hoursMode by remember {
        mutableStateOf(if (schedule != null && window == null) HoursMode.AllDay else HoursMode.Between)
    }
    var start by remember { mutableStateOf(window?.startMinute ?: DEFAULT_START) }
    var end by remember { mutableStateOf(window?.endMinute ?: DEFAULT_END) }
    var pickingApp by remember { mutableStateOf(false) }
    var pickingTime by remember { mutableStateOf<Bound?>(null) }

    val spec = build(app, senderMode, names, scheduleMode, days, hoursMode, start, end)

    DetailScaffold(title = if (existing == null) "New rule" else "Edit rule", onBack = onBack) {
        Column(
            Modifier.weight(1f).verticalScroll(rememberScrollState()),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Eyebrow("app")
            SettingRow(app?.let { appLabel(context, it) } ?: "None chosen", app) {
                OutlineAction("Choose") { pickingApp = true }
            }

            Eyebrow("from", Modifier.padding(top = 8.dp))
            Segmented(
                listOf(SenderMode.Anyone to "Anyone", SenderMode.Only to "Only these"),
                senderMode,
                onSelect = { senderMode = it },
            )
            if (senderMode == SenderMode.Only) {
                Text(
                    "Names must match exactly how the app shows the sender.",
                    style = AppTheme.type.rowMeta,
                    color = AppTheme.colors.onSurfaceTertiary,
                )
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(7.dp),
                    verticalArrangement = Arrangement.spacedBy(7.dp),
                ) {
                    names.forEach { name -> Chip("$name  ×", selected = true) { names = names - name } }
                }
                Row(verticalAlignment = Alignment.CenterVertically) {
                    OutlinedTextField(
                        value = typed,
                        onValueChange = { typed = it },
                        modifier = Modifier.weight(1f),
                        label = { Text("Sender") },
                        singleLine = true,
                    )
                    TextButton(
                        enabled = typed.isNotBlank() && typed.trim() !in names,
                        onClick = { names = names + typed.trim(); typed = "" },
                    ) { Text("Add") }
                }
                val suggestions = app?.let { seenSenders[it] }.orEmpty().filter { it !in names }
                if (suggestions.isNotEmpty()) {
                    Text(
                        "Recently seen",
                        style = AppTheme.type.rowMeta,
                        color = AppTheme.colors.onSurfaceTertiary,
                    )
                    FlowRow(
                        horizontalArrangement = Arrangement.spacedBy(7.dp),
                        verticalArrangement = Arrangement.spacedBy(7.dp),
                    ) {
                        suggestions.forEach { name -> Chip(name, selected = false) { names = names + name } }
                    }
                }
            }

            Eyebrow("when", Modifier.padding(top = 8.dp))
            Segmented(
                listOf(ScheduleMode.Always to "Any time", ScheduleMode.Weekly to "On a schedule"),
                scheduleMode,
                onSelect = { scheduleMode = it },
            )
            if (scheduleMode == ScheduleMode.Weekly) {
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(7.dp),
                    verticalArrangement = Arrangement.spacedBy(7.dp),
                ) {
                    Weekday.entries.forEach { day ->
                        Chip(shortName(day), day in days) {
                            days = if (day in days) days - day else days + day
                        }
                    }
                }
                Segmented(
                    listOf(HoursMode.AllDay to "All day", HoursMode.Between to "Between"),
                    hoursMode,
                    onSelect = { hoursMode = it },
                )
                if (hoursMode == HoursMode.Between) {
                    Row(
                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        OutlineAction(clock(start)) { pickingTime = Bound.Start }
                        Text("to", style = AppTheme.type.rowMeta)
                        OutlineAction(clock(end)) { pickingTime = Bound.End }
                    }
                    if (end < start) {
                        Text(
                            "Runs past midnight into the next day.",
                            style = AppTheme.type.rowMeta,
                            color = AppTheme.colors.onSurfaceTertiary,
                        )
                    }
                }
            }
            Spacer(Modifier.height(16.dp))
        }
        FilledAction("Save", Modifier.fillMaxWidth(), enabled = spec != null) {
            onSave(spec!!)
            onBack()
        }
    }

    if (pickingApp) {
        AppPicker(onDismiss = { pickingApp = false }) {
            if (it != app) names = emptyList()
            app = it
            pickingApp = false
        }
    }
    val bound = pickingTime ?: return
    TimeDialog(
        initial = if (bound == Bound.Start) start else end,
        onDismiss = { pickingTime = null },
    ) {
        if (bound == Bound.Start) start = it else end = it
        pickingTime = null
    }
}

private fun build(
    app: String?,
    senderMode: SenderMode,
    names: List<String>,
    scheduleMode: ScheduleMode,
    days: Set<Weekday>,
    hoursMode: HoursMode,
    start: UShort,
    end: UShort,
): NotificationRuleSpec? {
    if (app == null) return null
    val senders = when (senderMode) {
        SenderMode.Anyone -> RuleSenders.Anyone
        SenderMode.Only -> {
            if (names.isEmpty()) return null
            RuleSenders.Only(names)
        }
    }
    val schedule = when (scheduleMode) {
        ScheduleMode.Always -> RuleSchedule.Always
        ScheduleMode.Weekly -> {
            if (days.isEmpty()) return null
            val hours = when (hoursMode) {
                HoursMode.AllDay -> RuleHours.AllDay
                HoursMode.Between -> {
                    if (start == end) return null
                    RuleHours.Between(start, end)
                }
            }
            RuleSchedule.Weekly(Weekday.entries.filter { it in days }, hours)
        }
    }
    return NotificationRuleSpec(app, senders, schedule)
}

@Composable
private fun AppPicker(onDismiss: () -> Unit, onPick: (String) -> Unit) {
    val context = LocalContext.current
    val apps by produceState<List<AppChoice>?>(null) {
        value = withContext(Dispatchers.IO) { launchableApps(context) }
    }
    var query by remember { mutableStateOf("") }
    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = MaterialTheme.colorScheme.surfaceContainer,
        title = { Text("Choose an app") },
        text = {
            Column {
                OutlinedTextField(query, { query = it }, label = { Text("Search") }, singleLine = true)
                val shown = apps.orEmpty().filter {
                    query.isBlank() || it.label.contains(query.trim(), ignoreCase = true)
                }
                LazyColumn(Modifier.heightIn(max = 360.dp)) {
                    items(shown, key = { it.pkg }) { choice ->
                        Column(
                            Modifier.fillMaxWidth().clickable { onPick(choice.pkg) }.padding(vertical = 9.dp),
                        ) {
                            Text(choice.label, style = AppTheme.type.rowTitle)
                            Text(
                                choice.pkg,
                                style = AppTheme.type.rowMeta,
                                color = AppTheme.colors.onSurfaceTertiary,
                            )
                        }
                    }
                }
            }
        },
        confirmButton = {},
        dismissButton = { TextButton(onClick = onDismiss) { Text("Cancel") } },
    )
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun TimeDialog(initial: UShort, onDismiss: () -> Unit, onSet: (UShort) -> Unit) {
    val state = rememberTimePickerState(
        initialHour = initial.toInt() / 60,
        initialMinute = initial.toInt() % 60,
        is24Hour = true,
    )
    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = MaterialTheme.colorScheme.surfaceContainer,
        text = { TimePicker(state) },
        confirmButton = {
            TextButton(onClick = { onSet((state.hour * 60 + state.minute).toUShort()) }) { Text("Set") }
        },
        dismissButton = { TextButton(onClick = onDismiss) { Text("Cancel") } },
    )
}

private val DEFAULT_START: UShort = (16 * 60).toUShort()
private val DEFAULT_END: UShort = (19 * 60).toUShort()
