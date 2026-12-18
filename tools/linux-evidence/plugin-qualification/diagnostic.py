"""Read-only single RCON probe for the owned qualification instance."""
import plugin_probe

read = plugin_probe.read_packet


def traced_read(stream):
    packet = read(stream)
    print("reply", packet[0], packet[1], repr(packet[2][:180]), flush=True)
    return packet


plugin_probe.read_packet = traced_read
print("Roster", plugin_probe.query("ListPlayers"))
print("Groups", plugin_probe.query("Permissions.ListGroups"))
