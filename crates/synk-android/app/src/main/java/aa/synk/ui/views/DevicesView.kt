package aa.synk.ui.views

import aa.synk.R
import aa.synk.SynkApp
import aa.synk.nativebridge.SynkNative
import aa.synk.ui.components.SynkRows
import aa.synk.ui.components.SynkTheme
import android.content.Context
import android.text.InputType
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.EditText
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import android.widget.Toast
import org.json.JSONObject

/**
 * Devices overview screen mirroring the Synk Windows matte-black card & hairline row design.
 */
object DevicesView {

    /** What a discovered PC's `update_needed` value says to the user; null when the versions match. */
    fun updateNotice(updateNeeded: String): String? = when (updateNeeded) {
        "pc" -> "Update Synk on the PC"
        "phone" -> "Update this app"
        else -> null
    }

    /**
     * The manual address field. The caller keeps one instance and passes it to every [build], so
     * a rebuild triggered by an engine event does not lose what the user is typing.
     */
    fun newIpField(ctx: Context): EditText = EditText(ctx).apply {
        hint = "Windows LAN IP (e.g. 192.168.1.20)"
        setHintTextColor(SynkTheme.TEXT_MUTED)
        setTextColor(SynkTheme.TEXT_PRIMARY)
        textSize = 14f
        typeface = SynkTheme.fontRegular(ctx)
        inputType = InputType.TYPE_CLASS_TEXT
        setSingleLine(true)
        setPadding(SynkTheme.dp(ctx, 14), SynkTheme.dp(ctx, 12), SynkTheme.dp(ctx, 14), SynkTheme.dp(ctx, 12))
        background = SynkTheme.roundedBox(
            fillColor = SynkTheme.BG_CANVAS,
            strokeColor = SynkTheme.BORDER_SUBTLE,
            radiusPx = SynkTheme.dp(ctx, 10).toFloat(),
            strokePx = SynkTheme.dp(ctx, 1),
        )
    }

    /** [ipInput] must not have a parent: detach it from the previous screen first. */
    fun build(
        ctx: Context,
        app: SynkApp,
        snapshot: JSONObject,
        ipInput: EditText,
        onRefreshRequested: () -> Unit,
    ): View {
        val scroll = ScrollView(ctx).apply {
            isVerticalScrollBarEnabled = false
        }
        val col = LinearLayout(ctx).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(0, 0, 0, SynkTheme.dp(ctx, 20))
        }

        val isConnected = !snapshot.isNull("connected_host")
        val connectedHost = snapshot.optString("connected_host", "")
        val connectedIp = snapshot.optString("connected_ip", "")

        // Hero connection card
        val hero = SynkRows.surfaceCard(ctx)
        val heroTop = LinearLayout(ctx).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
        }
        val heroTitleCol = LinearLayout(ctx).apply {
            orientation = LinearLayout.VERTICAL
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        }
        heroTitleCol.addView(TextView(ctx).apply {
            text = if (isConnected) connectedHost else "Ready on LAN"
            textSize = 17f
            typeface = SynkTheme.fontSemiBold(ctx)
            setTextColor(SynkTheme.TEXT_PRIMARY)
        })
        heroTitleCol.addView(TextView(ctx).apply {
            text = if (isConnected) {
                "Connected · $connectedIp · mTLS 1.3"
            } else {
                "Listening for Windows Synk on local Wi-Fi"
            }
            textSize = 12.5f
            typeface = SynkTheme.fontRegular(ctx)
            setTextColor(SynkTheme.TEXT_SECONDARY)
            setPadding(0, SynkTheme.dp(ctx, 3), 0, 0)
        })
        heroTop.addView(heroTitleCol)
        heroTop.addView(SynkRows.monoPill(ctx, if (isConnected) "UDP" else "41720"))
        hero.addView(heroTop)

        if (isConnected) {
            hero.addView(View(ctx).apply {
                layoutParams = LinearLayout.LayoutParams(1, SynkTheme.dp(ctx, 14))
            })
            hero.addView(SynkRows.hairlineDivider(ctx))
            val btnRow = LinearLayout(ctx).apply {
                orientation = LinearLayout.HORIZONTAL
                setPadding(0, SynkTheme.dp(ctx, 14), 0, 0)
            }
            btnRow.addView(
                SynkRows.secondaryButton(ctx, "Disconnect") {
                    SynkNative.disconnectHost()
                    onRefreshRequested()
                }.apply {
                    layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
                },
            )
            hero.addView(btnRow)
        }
        col.addView(hero)

        // Nearby discovered Windows PCs
        col.addView(SynkRows.sectionLabel(ctx, "Nearby Windows PCs"))
        val discovered = snapshot.optJSONArray("discovered_hosts")
        if (discovered == null || discovered.length() == 0) {
            col.addView(TextView(ctx).apply {
                text = "Open Synk on your Windows PC on the same Wi-Fi network, or connect directly by IP below."
                textSize = 13f
                typeface = SynkTheme.fontRegular(ctx)
                setTextColor(SynkTheme.TEXT_MUTED)
                setPadding(0, SynkTheme.dp(ctx, 4), 0, SynkTheme.dp(ctx, 12))
            })
        } else {
            for (i in 0 until discovered.length()) {
                val h = discovered.getJSONObject(i)
                val name = h.optString("device_name")
                val ip = h.optString("ip")
                val port = h.optInt("control_port", 41721)
                val trusted = h.optBoolean("is_trusted", false)

                val row = LinearLayout(ctx).apply {
                    orientation = LinearLayout.HORIZONTAL
                    gravity = Gravity.CENTER_VERTICAL
                    setPadding(0, SynkTheme.dp(ctx, 12), 0, SynkTheme.dp(ctx, 12))
                }
                row.addView(ImageView(ctx).apply {
                    setImageResource(R.drawable.ic_pc)
                    layoutParams = LinearLayout.LayoutParams(SynkTheme.dp(ctx, 20), SynkTheme.dp(ctx, 20)).apply {
                        marginEnd = SynkTheme.dp(ctx, 14)
                    }
                })
                val textStack = LinearLayout(ctx).apply {
                    orientation = LinearLayout.VERTICAL
                    layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
                }
                textStack.addView(TextView(ctx).apply {
                    text = name
                    textSize = 15.5f
                    typeface = SynkTheme.fontSemiBold(ctx)
                    setTextColor(SynkTheme.TEXT_PRIMARY)
                })
                val update = updateNotice(h.optString("update_needed"))
                textStack.addView(TextView(ctx).apply {
                    text = update ?: "$ip:$port · ${if (trusted) "Paired" else "New PC"}"
                    textSize = 12.5f
                    typeface = SynkTheme.fontRegular(ctx)
                    setTextColor(SynkTheme.TEXT_SECONDARY)
                })
                row.addView(textStack)
                // A PC on another protocol version is listed but cannot be connected.
                if (update == null) {
                    val actionBtn = if (trusted) {
                        SynkRows.secondaryButton(ctx, "Connect") {
                            app.connect(ip, port, false)
                            Toast.makeText(ctx, "Connecting to $name…", Toast.LENGTH_SHORT).show()
                        }
                    } else {
                        SynkRows.primaryButton(ctx, "Pair") {
                            app.connect(ip, port, true)
                            Toast.makeText(ctx, "Pairing with $name…", Toast.LENGTH_SHORT).show()
                        }
                    }
                    row.addView(actionBtn)
                }
                col.addView(row)
                if (i < discovered.length() - 1) col.addView(SynkRows.hairlineDivider(ctx))
            }
        }

        // Direct LAN IP connect card
        col.addView(SynkRows.sectionLabel(ctx, "Direct LAN connect"))
        val manualCard = SynkRows.surfaceCard(ctx)
        manualCard.addView(ipInput)

        val btnRow = LinearLayout(ctx).apply {
            orientation = LinearLayout.HORIZONTAL
            setPadding(0, SynkTheme.dp(ctx, 12), 0, 0)
        }
        btnRow.addView(
            SynkRows.primaryButton(ctx, "Pair New PC") {
                val ip = ipInput.text.toString().trim()
                if (ip.isNotEmpty()) {
                    app.connect(ip, 41721, true)
                    Toast.makeText(ctx, "Pairing with $ip…", Toast.LENGTH_SHORT).show()
                }
            }.apply {
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                    marginEnd = SynkTheme.dp(ctx, 8)
                }
            },
        )
        btnRow.addView(
            SynkRows.secondaryButton(ctx, "Connect") {
                val ip = ipInput.text.toString().trim()
                if (ip.isNotEmpty()) {
                    app.connect(ip, 41721, false)
                    Toast.makeText(ctx, "Connecting to $ip…", Toast.LENGTH_SHORT).show()
                }
            }.apply {
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
            },
        )
        manualCard.addView(btnRow)
        col.addView(manualCard)

        // Paired hosts list
        val trustedHosts = snapshot.optJSONArray("trusted_hosts")
        if (trustedHosts != null && trustedHosts.length() > 0) {
            col.addView(SynkRows.sectionLabel(ctx, "Paired PCs"))
            for (i in 0 until trustedHosts.length()) {
                val h = trustedHosts.getJSONObject(i)
                val id = h.optString("device_id")
                val name = h.optString("device_name")
                val fp = h.optString("fingerprint_short")

                val row = LinearLayout(ctx).apply {
                    orientation = LinearLayout.HORIZONTAL
                    gravity = Gravity.CENTER_VERTICAL
                    setPadding(0, SynkTheme.dp(ctx, 12), 0, SynkTheme.dp(ctx, 12))
                }
                row.addView(ImageView(ctx).apply {
                    setImageResource(R.drawable.ic_shield)
                    layoutParams = LinearLayout.LayoutParams(SynkTheme.dp(ctx, 20), SynkTheme.dp(ctx, 20)).apply {
                        marginEnd = SynkTheme.dp(ctx, 14)
                    }
                })
                val stack = LinearLayout(ctx).apply {
                    orientation = LinearLayout.VERTICAL
                    layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
                }
                stack.addView(TextView(ctx).apply {
                    text = name
                    textSize = 15f
                    typeface = SynkTheme.fontSemiBold(ctx)
                    setTextColor(SynkTheme.TEXT_PRIMARY)
                })
                stack.addView(TextView(ctx).apply {
                    text = "Pinned · $fp"
                    textSize = 12f
                    typeface = SynkTheme.fontRegular(ctx)
                    setTextColor(SynkTheme.TEXT_SECONDARY)
                })
                row.addView(stack)
                row.addView(SynkRows.secondaryButton(ctx, "Forget") {
                    if (h.optString("ip") == app.lastHostIp) app.forgetLastHost()
                    SynkNative.forgetHost(id)
                    onRefreshRequested()
                })
                col.addView(row)
                if (i < trustedHosts.length() - 1) col.addView(SynkRows.hairlineDivider(ctx))
            }
        }

        scroll.addView(col)
        return scroll
    }
}
